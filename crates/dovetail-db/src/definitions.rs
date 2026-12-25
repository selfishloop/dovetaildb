//! Definitions as PostgreSQL writes them, for programs that read them from the system tables.

use dovetail_common::stack;
use dovetail_common::sql_type::PINNED_TYPE;
use dovetail_common::SqlType;
use dovetail_query::analyze::symbol;
use dovetail_query::cast::Names;
use dovetail_sql::{parse_expr_sql, BinaryOp, Expr, ForeignKeyAction, Literal, TriggerEvent, UnaryOp};

use crate::catalog::{quote, quote_name, Catalog, Constraint, ConstraintKind, Sequence, TableEntry, Trigger};
use crate::json_index::{JsonIndex, JsonIndexKind};
use crate::session::split_name;

/// An expression with parentheses and types like PostgreSQL, or only the needed parentheses if it shall be
/// `pretty`. `None` if it has something else in it.
fn expr_text(e: &Expr, table: Option<&TableEntry>, pretty: bool) -> Option<String> {
    if stack::is_low() {
        return stack::grow(|| expr_text(e, table, pretty));
    }
    let text = |e: &Expr| expr_text(e, table, pretty);
    let list = |all: &[Expr]| all.iter().map(text).collect::<Option<Vec<_>>>().map(|v| v.join(", "));
    let whole = |s: String| if pretty { s } else { format!("({s})") };
    // An operand
    let part = |child: &Expr, is_left: bool| {
        let s = text(child)?;
        Some(if pretty && !stands_alone(child, e, is_left) { format!("({s})") } else { s })
    };
    let is_varchar = |e: &Expr| match (e, table) {
        (Expr::Column { name, .. }, Some(t)) => {
            t.schema.column_index(name).is_some_and(|c| matches!(t.columns[c].ty, SqlType::Varchar(_)))
        }
        _ => false,
    };
    // A literal next to a value of an enumeration
    let enumeration = |e: &Expr| match (e, table) {
        (Expr::Column { name, .. }, Some(t)) => t.schema.column_index(name).map(|c| &t.columns[c].ty).filter(|ty| ty.enumeration().is_some()),
        _ => None,
    };
    let labels = |other: &Expr, e: &Expr, is_left: bool| match (e, enumeration(other)) {
        (Expr::Literal(Literal::String(s)), Some(ty)) => Some(format!("{}::{ty}", quote(s))),
        _ => part(e, is_left),
    };
    let cast = |s: String, is_simple: bool| if pretty && is_simple { s } else { format!("({s})") };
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
            other => whole(format!("- {}", part(other, false)?)),
        },
        Expr::UnaryOp { op: UnaryOp::Not, expr } => whole(format!("NOT {}", part(expr, false)?)),
        Expr::BinaryOp { op: op @ (BinaryOp::And | BinaryOp::Or), .. } => {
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
            parts(e, *op, &mut all);
            let all = all.into_iter().map(|e| part(e, true)).collect::<Option<Vec<_>>>()?;
            whole(all.join(&format!(" {} ", symbol(*op))))
        }
        Expr::BinaryOp { left, op, right } => {
            // Texts of limited length are compared as `text`.
            let side = |e: &Expr, other: &Expr, is_left| {
                Some(if is_varchar(e) { format!("{}::text", cast(text(e)?, true)) } else { labels(other, e, is_left)? })
            };
            let right_text = match &**right {
                Expr::Literal(Literal::String(path)) if matches!(op, BinaryOp::JsonHashArrow | BinaryOp::JsonHashText) => format!("{}::text[]", quote(path)),
                right => side(right, left, false)?,
            };
            whole(format!("{} {} {right_text}", side(left, right, true)?, symbol(*op)))
        }
        Expr::IsNull { expr, negated } => whole(format!("{} IS {}NULL", part(expr, false)?, if *negated { "NOT " } else { "" })),
        Expr::Cast { expr, ty } => match &**expr {
            // The name of a sequence is shown as a session finds it that did not change its search path.
            Expr::Literal(Literal::String(s)) if *ty == SqlType::RegClass => format!("{}::{ty}", quote(s.strip_prefix("public.").unwrap_or(s))),
            Expr::Literal(Literal::String(s)) => format!("{}::{ty}", quote(s)),
            // Every item has the type.
            Expr::Array(items) if matches!(ty, SqlType::Array(_)) && items.iter().all(|i| matches!(i, Expr::Literal(Literal::String(_)))) => {
                let item = ty.item().unwrap_or(ty);
                let items = items.iter().filter_map(|i| if let Expr::Literal(Literal::String(s)) = i { Some(format!("{}::{item}", quote(s))) } else { None });
                format!("ARRAY[{}]", items.collect::<Vec<_>>().join(", "))
            }
            other => format!("{}::{ty}", cast(text(other)?, stands_alone(other, e, false))),
        },
        Expr::InList { expr, list: items, negated } => {
            let (op, which) = if *negated { ("<>", "ALL") } else { ("=", "ANY") };
            let items = match enumeration(expr) {
                Some(_) => items.iter().map(|e| labels(expr, e, true)).collect::<Option<Vec<_>>>()?.join(", "),
                None => list(items)?,
            };
            whole(format!("{} {op} {which} (ARRAY[{items}])", part(expr, true)?))
        }
        Expr::Between { expr, low, high, negated: false, .. } => {
            let e = part(expr, true)?;
            let (low, high) = (whole(format!("{e} >= {}", labels(expr, low, false)?)), whole(format!("{e} <= {}", labels(expr, high, false)?)));
            whole(format!("{low} AND {high}"))
        }
        Expr::Case { operand, when_then, else_expr } => {
            let mut all = match operand {
                Some(e) => format!("\nCASE {}", text(e)?),
                None => "\nCASE".to_owned(),
            };
            for (when, then) in when_then {
                all += &format!("\n    WHEN {} THEN {}", text(when)?, text(then)?);
            }
            let default = else_expr.as_deref().map_or_else(|| Some("NULL".to_owned()), text)?;
            format!("{all}\n    ELSE {default}\nEND")
        }
        Expr::Subscript { expr, index } if matches!(**expr, Expr::Column { .. }) => format!("{}[{}]", text(expr)?, text(index)?),
        Expr::Function(call) if call.over.is_none() && call.filter.is_none() && call.order_by.is_empty() && !call.star => {
            match (&call.name[..], &call.args[..]) {
                ("current_timestamp" | "current_date" | "current_time" | "localtimestamp" | "localtime" | "current_user", []) => {
                    call.name.to_ascii_uppercase()
                }
                // What the parser makes of AT TIME ZONE
                ("timezone", [zone, time]) => whole(format!("{} AT TIME ZONE {}", part(time, true)?, part(zone, false)?)),
                (name @ ("coalesce" | "greatest" | "least" | "nullif"), args) => {
                    let of = args.iter().find(|e| enumeration(e).is_some());
                    let args = args.iter().map(|e| of.map_or_else(|| text(e), |of| labels(of, e, true)));
                    format!("{}({})", name.to_ascii_uppercase(), args.collect::<Option<Vec<_>>>()?.join(", "))
                }
                (name, args) => {
                    let is_search = matches!(name, "to_tsvector" | "json_to_tsvector" | "jsonb_to_tsvector" | "ts_headline") || name.ends_with("to_tsquery");
                    let args = args.iter().enumerate().map(|(i, e)| Some(match e {
                        // A search has the name of a language first.
                        Expr::Literal(Literal::String(s)) if i == 0 && args.len() > 1 && is_search => format!("{}::regconfig", quote(s)),
                        e if is_varchar(e) => format!("{}::text", cast(text(e)?, true)),
                        e => text(e)?,
                    }));
                    format!("{name}({})", args.collect::<Option<Vec<_>>>()?.join(", "))
                }
            }
        }
        _ => return None,
    })
}

/// If an operand needs no parentheses, by the rules of PostgreSQL's `isSimpleNode`.
fn stands_alone(child: &Expr, parent: &Expr, is_left: bool) -> bool {
    use BinaryOp::*;
    let is_logic = matches!(parent, Expr::BinaryOp { op: And | Or, .. } | Expr::UnaryOp { op: UnaryOp::Not, .. });
    let priority = |op: &BinaryOp| match op {
        Mul | Div | Mod => 2,
        Add | Sub => 1,
        _ => 0,
    };
    match child {
        Expr::BinaryOp { op: And, .. } | Expr::Between { .. } => matches!(parent, Expr::BinaryOp { op: And | Or, .. }),
        Expr::BinaryOp { op: Or, .. } => matches!(parent, Expr::BinaryOp { op: Or, .. }),
        Expr::BinaryOp { op, .. } => match parent {
            Expr::BinaryOp { op: outer, .. } if !is_logic => {
                let (inner, outer) = (priority(op), priority(outer));
                inner > 0 && outer > 0 && (inner > outer || inner == outer && is_left)
            }
            _ => is_logic,
        },
        Expr::InList { .. } => false,
        Expr::UnaryOp { op: UnaryOp::Neg, expr } if !matches!(**expr, Expr::Literal(_)) => is_logic,
        Expr::UnaryOp { op: UnaryOp::Not, .. } | Expr::IsNull { .. } => is_logic,
        Expr::Cast { expr, .. } => stands_alone(expr, parent, is_left),
        _ => true,
    }
}

/// The expression of a CHECK, an index or a generated column.
pub(crate) fn expression(sql: &str, table: &TableEntry) -> String {
    shown(sql, table, false)
}

fn shown(sql: &str, table: &TableEntry, pretty: bool) -> String {
    parse_expr_sql(sql).ok().and_then(|e| expr_text(&e, Some(table), pretty)).unwrap_or_else(|| if pretty { sql.into() } else { format!("({sql})") })
}

/// What [`expression`] or [`default`] has given, with only the needed parentheses.
pub(crate) fn pretty(sql: &str) -> String {
    parse_expr_sql(sql).ok().and_then(|e| expr_text(&e, None, true)).unwrap_or_else(|| sql.to_owned())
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
        e => expr_text(e, None, false).unwrap_or_else(|| sql.to_owned()),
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

pub(crate) fn constraint(catalog: &Catalog, table: &TableEntry, constraint: &Constraint, pretty: bool) -> String {
    let flags = constraint.flags;
    let words = [
        (flags.no_inherit, " NO INHERIT"),
        (flags.deferrable, " DEFERRABLE"),
        (flags.deferred, " INITIALLY DEFERRED"),
        (flags.not_valid, " NOT VALID"),
    ];
    let words: String = words.iter().filter(|(on, _)| *on).map(|(_, word)| *word).collect();
    plain_constraint(catalog, table, constraint, pretty) + &words
}

fn plain_constraint(catalog: &Catalog, table: &TableEntry, constraint: &Constraint, pretty: bool) -> String {
    match &constraint.kind {
        ConstraintKind::PrimaryKey(columns) => format!("PRIMARY KEY ({})", names(table, columns)),
        ConstraintKind::Unique { columns, nulls_not_distinct } => {
            format!("UNIQUE {}({})", if *nulls_not_distinct { "NULLS NOT DISTINCT " } else { "" }, names(table, columns))
        }
        ConstraintKind::Check(sql) => format!("CHECK ({})", shown(sql, table, pretty)),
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
pub(crate) fn json_path(column: &str, path: &str) -> String {
    let keys: Vec<&str> = path.trim_start_matches('$').split('.').filter(|k| !k.is_empty()).collect();
    let step = |(i, key): (usize, &&str)| (if i + 1 == keys.len() { "->>" } else { "->" }, quote(key));
    keys.iter().enumerate().map(step).fold(column.to_owned(), |e, (arrow, key)| format!("({e} {arrow} {key}::text)"))
}

/// Names for the columns of an index, of which no two are the same.
pub(crate) fn different_names<'n>(names: impl Iterator<Item = &'n str>) -> Vec<String> {
    let mut all: Vec<String> = vec![];
    for name in names {
        let mut numbered = std::iter::once(name.to_owned()).chain((1..).map(|i| format!("{name}{i}")));
        all.extend(numbered.find(|n| !all.contains(n)));
    }
    all
}

/// A stored text with the names that types have now.
pub(crate) fn with_names(sql: &str, names: &dyn Names) -> String {
    let mark = format!("\"{PINNED_TYPE}");
    let mut parts = sql.split(&mark[..]);
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        match part.split_once('"').and_then(|(oid, rest)| Some((oid.parse().ok()?, rest))) {
            Some((oid, rest)) => out += &(names.name_of(&SqlType::RegType, oid) + rest),
            None => out += part,
        }
    }
    out
}

/// The names and the types of the columns of an index, with those of `INCLUDE` at the end.
pub(crate) fn index_columns(table: &TableEntry, index: &JsonIndex) -> Vec<(String, SqlType)> {
    let columns = index.columns();
    let (names, types): (Vec<&str>, Vec<SqlType>) = columns.iter().chain(&index.include).map(|c| match index.expression(*c) {
        Some(e) => (e.name(), e.ty.clone()),
        None if matches!(index.kind, JsonIndexKind::PathExpression { .. }) && *c == index.json_col_idx => ("expr", SqlType::Text),
        None => (&table.schema.columns[*c].name[..], table.columns[*c].ty.clone()),
    }).unzip();
    different_names(names.into_iter()).into_iter().zip(types).collect()
}

/// A column of an index as `CREATE INDEX` has it.
pub(crate) fn index_column(table: &TableEntry, index: &JsonIndex, column: usize, pretty: bool) -> String {
    match (index.expression(column), &index.kind) {
        (None, JsonIndexKind::PathExpression { path_str, .. }) if column == index.json_col_idx => {
            let text = json_path(&quote_name(&table.schema.columns[column].name), path_str);
            if pretty { text } else { format!("({text})") }
        }
        (None, _) => quote_name(&table.schema.columns[column].name),
        (Some(e), _) => {
            let text = shown(&e.sql, table, pretty);
            // Other expressions than calls need parentheses.
            if matches!(e.ast, Expr::Function(_)) { text } else { format!("({text})") }
        }
    }
}

/// `index` is `None` for the primary key that is the key of the rows in storage. `on` is the name of the
/// table as it shall be shown.
pub(crate) fn index(table: &TableEntry, on: &str, name: &str, index: Option<&JsonIndex>, pretty: bool) -> String {
    let (unique, method, what, predicate) = match index {
        None => (true, "btree", names(table, table.primary_key().map_or(&[], |(_, columns)| columns)), None),
        Some(index) => {
            let order = |i: usize| match index.orders.get(i) {
                Some(1) => " DESC NULLS LAST",
                Some(2) => " NULLS FIRST",
                Some(3) => " DESC",
                _ => "",
            };
            let columns = index.columns().into_iter().enumerate().map(|(i, c)| index_column(table, index, c, pretty) + order(i));
            let columns = columns.collect::<Vec<_>>().join(", ");
            let (method, what) = match &index.kind {
                JsonIndexKind::ScalarBTree | JsonIndexKind::CompositeBTree { .. } | JsonIndexKind::PathExpression { .. } => ("btree", columns),
                JsonIndexKind::Gin => ("gin", columns),
                JsonIndexKind::Fts => ("fts", columns),
            };
            (index.unique, method, what, index.predicate.as_ref().map(|p| p.sql.clone()))
        }
    };
    let unique = if unique { "UNIQUE " } else { "" };
    let mut more = String::new();
    if let Some(index) = index {
        if !index.include.is_empty() {
            more = format!(" INCLUDE ({})", names(table, &index.include));
        }
        if index.nulls_not_distinct {
            more += " NULLS NOT DISTINCT";
        }
    }
    let predicate = predicate.map_or(String::new(), |p| format!(" WHERE {}", shown(&p, table, pretty)));
    let name = quote_name(split_name(name).1);
    format!("CREATE {unique}INDEX {name} ON {on} USING {method} ({what}){more}{predicate}")
}

pub(crate) fn trigger(table: &TableEntry, trigger: &Trigger) -> String {
    let timing = format!("{:?}", trigger.timing).to_ascii_uppercase();
    let columns: Vec<_> = trigger.columns.iter().map(|c| quote_name(c)).collect();
    // In the order of PostgreSQL.
    let events = [TriggerEvent::Insert, TriggerEvent::Delete, TriggerEvent::Update].into_iter().filter(|e| trigger.events.contains(e));
    let events: Vec<_> = events.map(|event| match event {
        TriggerEvent::Update if !columns.is_empty() => format!("UPDATE OF {}", columns.join(", ")),
        _ => format!("{event:?}").to_ascii_uppercase(),
    }).collect();
    let event = events.join(" OR ");
    let condition = trigger.condition.as_ref().map_or(String::new(), |c| format!("WHEN {c} "));
    let (name, table) = (quote_name(&trigger.name), full(table.name()));
    format!("CREATE TRIGGER {name} {timing} {event} ON {table} FOR EACH ROW {condition}BEGIN {}; END", trigger.bodies.join("; "))
}

/// The function call that a column with this sequence has as its default.
pub(crate) fn sequence_name(sequence: &Sequence) -> String {
    short(&sequence.name)
}
