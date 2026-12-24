//! Definitions as PostgreSQL writes them, for programs that read them from the system tables.

use dovetail_common::stack;
use dovetail_common::SqlType;
use dovetail_query::analyze::symbol;
use dovetail_sql::{parse_expr_sql, BinaryOp, Expr, ForeignKeyAction, Literal, UnaryOp};

use crate::catalog::{quote, quote_name, Catalog, Constraint, ConstraintKind, Sequence, TableEntry, Trigger};
use crate::json_index::{JsonIndex, JsonIndexKind};
use crate::session::split_name;

/// An expression with parentheses and types like PostgreSQL. `None` if it has something else in it.
fn expr_text(e: &Expr, table: Option<&TableEntry>) -> Option<String> {
    if stack::is_low() {
        return stack::grow(|| expr_text(e, table));
    }
    let text = |e: &Expr| expr_text(e, table);
    let list = |all: &[Expr]| all.iter().map(text).collect::<Option<Vec<_>>>().map(|v| v.join(", "));
    Some(match e {
        Expr::Literal(Literal::Null) => "NULL".into(),
        Expr::Literal(Literal::Bool(b)) => b.to_string(),
        Expr::Literal(Literal::Int(n)) if *n < 0 => format!("'{n}'::integer"),
        Expr::Literal(Literal::Int(n)) => n.to_string(),
        Expr::Literal(Literal::Number(n)) => n.clone(),
        Expr::Literal(Literal::String(s)) => format!("{}::text", quote(s)),
        Expr::Column { name, .. } => quote_name(name),
        Expr::UnaryOp { op: UnaryOp::Neg, expr } => match &**expr {
            Expr::Literal(Literal::Int(n)) => format!("'-{n}'::integer"),
            Expr::Literal(Literal::Number(n)) => format!("'-{n}'::numeric"),
            other => format!("(- {})", text(other)?),
        },
        Expr::UnaryOp { op: UnaryOp::Not, expr } => format!("(NOT {})", text(expr)?),
        Expr::BinaryOp { left, op: op @ (BinaryOp::And | BinaryOp::Or), right } => {
            fn parts<'e>(e: &'e Expr, wanted: BinaryOp, out: &mut Vec<&'e Expr>) {
                if stack::is_low() {
                    return stack::grow(|| parts(e, wanted, out));
                }
                match e {
                    Expr::BinaryOp { left, op, right } if *op == wanted => {
                        parts(left, wanted, out);
                        parts(right, wanted, out);
                    }
                    other => out.push(other),
                }
            }
            let mut all = vec![];
            parts(left, *op, &mut all);
            parts(right, *op, &mut all);
            let all = all.into_iter().map(text).collect::<Option<Vec<_>>>()?;
            format!("({})", all.join(&format!(" {} ", symbol(*op))))
        }
        Expr::BinaryOp { left, op, right } => {
            let is_varchar = |e: &Expr| match (e, table) {
                (Expr::Column { name, .. }, Some(t)) => {
                    t.schema.column_index(name).is_some_and(|c| matches!(t.columns[c].ty, SqlType::Varchar(_)))
                }
                _ => false,
            };
            // Texts of limited length are compared as `text`.
            let side = |e: &Expr| Some(if is_varchar(e) { format!("({})::text", text(e)?) } else { text(e)? });
            format!("({} {} {})", side(left)?, symbol(*op), side(right)?)
        }
        Expr::IsNull { expr, negated } => format!("({} IS {}NULL)", text(expr)?, if *negated { "NOT " } else { "" }),
        Expr::Cast { expr, ty } => match &**expr {
            // The name of a sequence is shown as a session finds it that did not change its search path.
            Expr::Literal(Literal::String(s)) if *ty == SqlType::RegClass => format!("{}::{ty}", quote(s.strip_prefix("public.").unwrap_or(s))),
            Expr::Literal(Literal::String(s)) => format!("{}::{ty}", quote(s)),
            other => format!("({})::{ty}", text(other)?),
        },
        Expr::InList { expr, list: items, negated } => {
            let (op, which) = if *negated { ("<>", "ALL") } else { ("=", "ANY") };
            format!("({} {op} {which} (ARRAY[{}]))", text(expr)?, list(items)?)
        }
        Expr::Between { expr, low, high, negated: false, .. } => {
            let e = text(expr)?;
            format!("(({e} >= {}) AND ({e} <= {}))", text(low)?, text(high)?)
        }
        Expr::Function(call) if call.over.is_none() && call.filter.is_none() && call.order_by.is_empty() && !call.star => {
            match (&call.name[..], &call.args[..]) {
                ("current_timestamp" | "current_date" | "current_time" | "localtimestamp" | "localtime" | "current_user", []) => {
                    call.name.to_ascii_uppercase()
                }
                (name, args) => format!("{name}({})", list(args)?),
            }
        }
        _ => return None,
    })
}

/// The expression of a CHECK, an index or a generated column.
pub(crate) fn expression(sql: &str, table: &TableEntry) -> String {
    parse_expr_sql(sql).ok().and_then(|e| expr_text(&e, Some(table))).unwrap_or_else(|| format!("({sql})"))
}

/// The default of a column.
pub(crate) fn default(sql: &str, ty: &SqlType) -> String {
    let Ok(e) = parse_expr_sql(sql) else { return sql.to_owned() };
    let own = |value: &str| match ty {
        SqlType::Array(_) => format!("{}::{}", quote(value), ty.base()),
        ty => format!("{}::{}", quote(value), ty.base()),
    };
    match &e {
        Expr::Literal(Literal::String(s)) => own(s),
        Expr::Literal(Literal::Null) => format!("NULL::{}", ty.base()),
        e => expr_text(e, None).unwrap_or_else(|| sql.to_owned()),
    }
}

fn names(table: &TableEntry, columns: &[usize]) -> String {
    columns.iter().map(|c| quote_name(&table.schema.columns[*c].name)).collect::<Vec<_>>().join(", ")
}

/// A name with its schema.
pub(crate) fn full(name: &str) -> String {
    let (schema, short) = split_name(name);
    format!("{}.{}", quote_name(schema), quote_name(short))
}

fn short(name: &str) -> String {
    match split_name(name) {
        ("public", name) => quote_name(name),
        _ => full(name),
    }
}

fn action(name: &str, action: ForeignKeyAction) -> String {
    let what = match action {
        ForeignKeyAction::NoAction => return String::new(),
        ForeignKeyAction::Restrict => "RESTRICT",
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::SetDefault => "SET DEFAULT",
    };
    format!(" ON {name} {what}")
}

pub(crate) fn constraint(catalog: &Catalog, table: &TableEntry, constraint: &Constraint) -> String {
    match &constraint.kind {
        ConstraintKind::PrimaryKey(columns) => format!("PRIMARY KEY ({})", names(table, columns)),
        ConstraintKind::Unique { columns, nulls_not_distinct } => {
            format!("UNIQUE {}({})", if *nulls_not_distinct { "NULLS NOT DISTINCT " } else { "" }, names(table, columns))
        }
        ConstraintKind::Check(sql) => format!("CHECK ({})", expression(sql, table)),
        ConstraintKind::ForeignKey(key) => {
            let Some(other) = catalog.table_with_id(key.table) else { return String::new() };
            format!(
                "FOREIGN KEY ({}) REFERENCES {}({}){}{}",
                names(table, &key.columns),
                short(other.name()),
                names(other, &key.ref_columns),
                action("UPDATE", key.on_update),
                action("DELETE", key.on_delete)
            )
        }
    }
}

/// `$.a.b` as an expression.
fn json_path(column: &str, path: &str) -> String {
    let keys: Vec<&str> = path.trim_start_matches('$').split('.').filter(|k| !k.is_empty()).collect();
    let step = |(i, key): (usize, &&str)| (if i + 1 == keys.len() { "->>" } else { "->" }, quote(key));
    keys.iter().enumerate().map(step).fold(column.to_owned(), |e, (arrow, key)| format!("({e} {arrow} {key}::text)"))
}

/// `index` is `None` for the primary key that is the key of the rows in storage.
pub(crate) fn index(table: &TableEntry, name: &str, index: Option<&JsonIndex>) -> String {
    let (unique, method, what, predicate) = match index {
        None => (true, "btree", names(table, table.primary_key().map_or(&[], |(_, columns)| columns)), None),
        Some(index) => {
            let columns = names(table, &index.columns());
            let (method, what) = match &index.kind {
                JsonIndexKind::ScalarBTree | JsonIndexKind::CompositeBTree { .. } => ("btree", columns),
                JsonIndexKind::PathExpression { path_str, .. } => ("btree", json_path(&columns, path_str)),
                JsonIndexKind::Gin => ("gin", columns),
                JsonIndexKind::Fts => ("fts", columns),
            };
            (index.unique, method, what, index.predicate.as_ref().map(|p| p.sql.clone()))
        }
    };
    let unique = if unique { "UNIQUE " } else { "" };
    let predicate = predicate.map_or(String::new(), |p| format!(" WHERE {}", expression(&p, table)));
    let name = quote_name(split_name(name).1);
    format!("CREATE {unique}INDEX {name} ON {} USING {method} ({what}){predicate}", full(table.name()))
}

pub(crate) fn trigger(table: &TableEntry, trigger: &Trigger) -> String {
    let timing = format!("{:?}", trigger.timing).to_ascii_uppercase();
    let event = format!("{:?}", trigger.event).to_ascii_uppercase();
    let (name, table) = (quote_name(&trigger.name), full(table.name()));
    format!("CREATE TRIGGER {name} {timing} {event} ON {table} FOR EACH ROW BEGIN {}; END", trigger.bodies.join("; "))
}

/// The function call that a column with this sequence has as its default.
pub(crate) fn sequence_name(sequence: &Sequence) -> String {
    short(&sequence.name)
}
