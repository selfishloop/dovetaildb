//! Expressions: names, types, the choice of operators and functions.

use dovetail_common::stack;
use dovetail_common::{DovetailError, Result, SqlType, Value};
use dovetail_sql::{
    At, BinaryOp, Expr as Ast, FrameExclude, FrameUnits, FunctionCall, JsonKind, Literal, SelectStmt, UnaryOp, WindowFrameBound, WindowSpec,
};

use super::write::MERGE_ACTION;
use super::{table_oid, check_groupable, check_sortable, error, one_of, sort_key, Analyzer, Ctes, Frame, Query, Typed};
use crate::cast::{common_type, CastKind};
use crate::func::aggregate::Aggregate;
use crate::func::{self, Kind, Resolved, Volatility};
use crate::plan::*;

/// Where an expression stands, which decides what it may contain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Place {
    /// The select list and ORDER BY.
    Select,
    Having,
    /// Inside of an aggregate.
    Aggregate,
    /// Inside of a window function.
    Window,
    /// Another clause with this name.
    Clause(&'static str),
    Limit(&'static str),
}

/// The functions that run in steps of their own.
#[derive(Default)]
pub(crate) struct Found {
    pub aggregates: Vec<AggregateCall>,
    /// The arguments of each GROUPING.
    pub groupings: Vec<Vec<Expr>>,
    pub windows: Vec<Window>,
    pub window_calls: Vec<WindowCall>,
    pub sets: Vec<SetCall>,
}

pub(crate) struct Ctx<'c> {
    pub frame: &'c Frame<'c>,
    pub ctes: &'c Ctes,
    pub place: Place,
    pub windows: &'c [(String, WindowSpec)],
    pub found: Found,
}

impl<'c> Ctx<'c> {
    pub fn new(frame: &'c Frame<'c>, ctes: &'c Ctes, place: Place) -> Ctx<'c> {
        Ctx { frame, ctes, place, windows: &[], found: Found::default() }
    }
}

/// The name of a column of the result that has no alias.
pub fn output_name(e: &Ast) -> Option<&str> {
    name_of(e).map(|n| n.0)
}

/// The name for an expression, and if a cast or CASE around it leaves it as it is.
fn name_of(e: &Ast) -> Option<(&str, bool)> {
    let name = match e {
        Ast::Column { name, .. } | Ast::Field { name, .. } => name,
        Ast::Function(call) => match call.name.as_str() {
            "strpos" => "position",
            "__is_json" => return None,
            name => name,
        },
        Ast::Cast { expr, ty } => return name_of(expr).filter(|n| n.1).or_else(|| Some((type_name(ty), false))),
        Ast::Case { else_expr, .. } => {
            return else_expr.as_deref().and_then(name_of).filter(|n| n.1).or(Some(("case", false)));
        }
        Ast::Array(_) | Ast::ArraySubquery(_) => "array",
        Ast::Json(json) => match &json.kind {
            JsonKind::Object { .. } => "json_object",
            JsonKind::Array { .. } => "json_array",
            JsonKind::Aggregate(name) => name,
            JsonKind::Scalar => "json_scalar",
            JsonKind::Serialize => "json_serialize",
            JsonKind::Parse { .. } | JsonKind::Document => "json",
            JsonKind::Exists { .. } => "json_exists",
            JsonKind::Value { .. } => "json_value",
            JsonKind::Query { .. } => "json_query",
        },
        Ast::Row(_) => "row",
        Ast::Exists(_) => "exists",
        Ast::ScalarSubquery(q) => match q.projection.first() {
            Some(dovetail_sql::SelectItem::Expr { alias: Some(alias), .. }) => alias,
            Some(dovetail_sql::SelectItem::Expr { expr, .. }) => return name_of(expr),
            _ => return None,
        },
        Ast::Subscript { expr, .. } | Ast::Slice { expr, .. } | Ast::Collate { expr, .. } => return name_of(expr),
        _ => return None,
    };
    Some((name, true))
}

/// The internal name of a type, as in `pg_type.typname`.
pub fn type_name(ty: &SqlType) -> &str {
    use SqlType::*;
    match ty {
        Bool => "bool",
        Int2 => "int2",
        Int4 => "int4",
        Int8 => "int8",
        Float4 => "float4",
        Float8 => "float8",
        Numeric(_) => "numeric",
        Text => "text",
        Varchar(_) => "varchar",
        Char(_) => "bpchar",
        Name => "name",
        Bytea => "bytea",
        Json => "json",
        Jsonb => "jsonb",
        JsonPath => "jsonpath",
        TsVector => "tsvector",
        TsQuery => "tsquery",
        RegConfig => "regconfig",
        Date => "date",
        Time(_) => "time",
        Timestamp(_) => "timestamp",
        TimestampTz(_) => "timestamptz",
        Interval => "interval",
        Uuid => "uuid",
        Oid => "oid",
        RegClass => "regclass",
        RegType => "regtype",
        RegProc => "regproc",
        RegNamespace => "regnamespace",
        RegRole => "regrole",
        InternalChar => "char",
        Xid => "xid",
        NodeTree => "pg_node_tree",
        AclItem => "aclitem",
        Array(item) => type_name(item),
        Vector(item) => if **item == Int2 { "int2vector" } else { "oidvector" },
        Record | Row(_) => "record",
        Void => "void",
        Unknown => "unknown",
        Enum(ty) => ty.short_name(),
        Named(name) => name.split_once('.').map_or(name, |(_, name)| name),
    }
}

fn comparison(op: BinaryOp) -> Option<CompareOp> {
    Some(match op {
        BinaryOp::Eq => CompareOp::Eq,
        BinaryOp::Ne => CompareOp::Ne,
        BinaryOp::Lt => CompareOp::Lt,
        BinaryOp::Le => CompareOp::Le,
        BinaryOp::Gt => CompareOp::Gt,
        BinaryOp::Ge => CompareOp::Ge,
        _ => return None,
    })
}

/// How an operator is written.
pub fn symbol(op: BinaryOp) -> &'static str {
    use BinaryOp::*;
    match op {
        And => "AND",
        Or => "OR",
        Eq => "=",
        Ne => "<>",
        Lt => "<",
        Le => "<=",
        Gt => ">",
        Ge => ">=",
        Add => "+",
        Sub => "-",
        Mul => "*",
        Div => "/",
        Mod => "%",
        Concat => "||",
        JsonArrow => "->",
        JsonArrowText => "->>",
        JsonHashArrow => "#>",
        JsonHashText => "#>>",
        JsonContains => "@>",
        JsonContainedBy => "<@",
        JsonKeyExists => "?",
        JsonAnyKey => "?|",
        JsonAllKeys => "?&",
        JsonDeletePath => "#-",
        JsonPathExists => "@?",
        JsonPathMatch => "@@",
        RegexMatch => "~",
        RegexIMatch => "~*",
        RegexNotMatch => "!~",
        RegexNotIMatch => "!~*",
        Pow => "^",
        BitAnd => "&",
        BitOr => "|",
        BitXor => "#",
        ShiftLeft => "<<",
        ShiftRight => ">>",
        Overlap => "&&",
        Follows => "<->",
        StartsWith => "^@",
        Like => "~~",
        NotLike => "!~~",
        ILike => "~~*",
        NotILike => "!~~*",
        IsDistinct => "IS DISTINCT FROM",
        IsNotDistinct => "IS NOT DISTINCT FROM",
    }
}

fn not(e: Expr) -> Expr {
    match e {
        Expr::Const(Value::Bool(b)) => truth(!b),
        Expr::Const(Value::Null) => Expr::Const(Value::Null),
        e => Expr::Not(Box::new(e)),
    }
}

/// Joins conditions by AND or OR without those that are constant.
fn connect(items: Vec<Expr>, all: bool) -> Expr {
    let mut flat = vec![];
    for item in items {
        match item {
            Expr::Const(Value::Bool(b)) if b == all => {}
            Expr::Const(Value::Bool(_)) => return truth(!all),
            Expr::And(more) if all => flat.extend(more),
            Expr::Or(more) if !all => flat.extend(more),
            other => flat.push(other),
        }
    }
    match flat.len() {
        0 => truth(all),
        1 => flat.remove(0),
        _ if all => Expr::And(flat),
        _ => Expr::Or(flat),
    }
}

fn is_json_builder(name: &str) -> bool {
    matches!(
        name.trim_end_matches("_strict").trim_end_matches("_unique"),
        "to_json" | "to_jsonb" | "row_to_json" | "json_agg" | "jsonb_agg" | "json_build_object" | "jsonb_build_object"
            | "json_build_array" | "jsonb_build_array" | "json_object_agg" | "jsonb_object_agg"
    )
}

impl Analyzer<'_> {
    pub(crate) fn expr(&self, e: &Ast, ctx: &mut Ctx) -> Result<Typed> {
        if stack::is_low() {
            return stack::grow(|| self.expr(e, ctx));
        }
        Ok(match e {
            Ast::Literal(literal) => self.literal(literal)?,
            // The first one is $1.
            Ast::Param(number) => {
                let i = number - 1;
                let mut params = self.params.borrow_mut();
                if params.len() <= i {
                    params.resize(i + 1, SqlType::Unknown);
                }
                Typed::new(Expr::Param(i), params[i].clone())
            }
            Ast::Column { table, name, at } => self.column(table.as_deref(), name, *at, ctx)?,
            Ast::BinaryOp { left, op: op @ (BinaryOp::And | BinaryOp::Or), right } => {
                let left = self.expr(left, ctx)?;
                let left = self.truth(left, symbol(*op))?;
                let right = self.expr(right, ctx)?;
                let right = self.truth(right, symbol(*op))?;
                Typed::new(connect(vec![left, right], *op == BinaryOp::And), SqlType::Bool)
            }
            Ast::BinaryOp { left, op: op @ (BinaryOp::IsDistinct | BinaryOp::IsNotDistinct), right } => {
                let negated = *op == BinaryOp::IsNotDistinct;
                if let (Ast::Row(left), Ast::Row(right)) = (&**left, &**right) {
                    let pairs = self.row_pairs(left, right, ctx)?;
                    let parts = pairs.into_iter().map(|(l, r)| self.distinct(l, r, negated)).collect::<Result<_>>()?;
                    return Ok(Typed::new(connect(parts, negated), SqlType::Bool));
                }
                let (left, right) = (self.expr(left, ctx)?, self.expr(right, ctx)?);
                Typed::new(self.distinct(left, right, negated)?, SqlType::Bool)
            }
            Ast::BinaryOp { left, op, right } => match comparison(*op) {
                Some(op) => self.comparison(op, left, right, ctx)?,
                None => {
                    let args = vec![self.expr(left, ctx)?, self.expr(right, ctx)?];
                    self.call(symbol(*op), args)?
                }
            },
            Ast::UnaryOp { op, expr } => {
                if let (UnaryOp::Neg, Ast::Literal(Literal::Number(n))) = (op, &**expr) {
                    // The smallest integers are written as a negated larger number.
                    if let Ok(n) = format!("-{n}").parse::<i64>() {
                        return Ok(Typed::new(Expr::Const(Value::Int64(n)), SqlType::Int8));
                    }
                }
                let value = self.expr(expr, ctx)?;
                let name = match op {
                    UnaryOp::Not => return Ok(Typed::new(not(self.truth(value, "NOT")?), SqlType::Bool)),
                    UnaryOp::Neg => "-",
                    UnaryOp::Plus => "+",
                    UnaryOp::BitNot => "~",
                    UnaryOp::Abs => "@",
                    UnaryOp::Sqrt => "|/",
                    UnaryOp::Cbrt => "||/",
                    UnaryOp::QueryNot => "!!",
                };
                self.call(name, vec![value])?
            }
            Ast::IsNull { expr, negated } => {
                if let Ast::Row(items) = &**expr {
                    let parts = items.iter().map(|e| Ok(Expr::IsNull { expr: Box::new(self.expr(e, ctx)?.expr), negated: *negated }));
                    return Ok(Typed::new(connect(parts.collect::<Result<_>>()?, true), SqlType::Bool));
                }
                let value = self.expr(expr, ctx)?;
                Typed::new(Expr::IsNull { expr: Box::new(value.expr), negated: *negated }, SqlType::Bool)
            }
            Ast::IsBool { expr, value, negated } => {
                let typed = self.expr(expr, ctx)?;
                let expr = Box::new(self.truth(typed, "IS")?);
                Typed::new(Expr::IsBool { expr, value: *value, negated: *negated }, SqlType::Bool)
            }
            Ast::InList { expr, list, negated } => {
                let found = self.in_list(expr, list, ctx)?;
                Typed::new(if *negated { not(found) } else { found }, SqlType::Bool)
            }
            Ast::Between { expr, low, high, negated, symmetric } => {
                let found = self.between(expr, low, high, *symmetric, ctx)?;
                Typed::new(if *negated { not(found) } else { found }, SqlType::Bool)
            }
            Ast::Like { expr, pattern, escape, negated, case_insensitive } => {
                let name = match (negated, case_insensitive) {
                    (false, false) => "~~",
                    (true, false) => "!~~",
                    (false, true) => "~~*",
                    (true, true) => "!~~*",
                };
                let mut args = vec![self.expr(expr, ctx)?, self.expr(pattern, ctx)?];
                if let Some(escape) = escape {
                    args.push(self.expr(escape, ctx)?);
                }
                self.call(name, args)?
            }
            Ast::Cast { expr, ty } => {
                let ty = &self.db.known_type(ty)?;
                // `ARRAY[]::int[]` has no other hint of its type.
                let value = match (&**expr, ty.item()) {
                    (Ast::Array(items), Some(item)) => return self.array(items, Some(item), ctx).and_then(|a| {
                        Ok(Typed::new(self.cast(a, ty, CastKind::Explicit)?, ty.clone()))
                    }),
                    _ => self.expr(expr, ctx)?,
                };
                Typed::new(self.cast(value, ty, CastKind::Explicit)?, ty.clone())
            }
            Ast::Function(call) => self.function(call, ctx)?,
            Ast::Json(json) => self.json(json, ctx)?,
            Ast::Case { operand, when_then, else_expr } => self.case(operand.as_deref(), when_then, else_expr.as_deref(), ctx)?,
            Ast::Array(items) => self.array(items, None, ctx)?,
            Ast::Row(items) => {
                let items = items.iter().map(|e| self.expr(e, ctx)).collect::<Result<Vec<_>>>()?;
                record(items)
            }
            Ast::Subscript { .. } | Ast::Slice { .. } => self.subscript(e, ctx)?,
            Ast::Field { expr, name } => match &**expr {
                Ast::Column { table: None, name: table, .. } => match self.column(Some(table), name, At::NOWHERE, ctx) {
                    Err(e) if e.sqlstate() == "42P01" => {
                        let value = self.expr(expr, ctx).map_err(|_| e)?;
                        self.field(value, name)?
                    }
                    found => found?,
                },
                _ => {
                    let value = self.expr(expr, ctx)?;
                    self.field(value, name)?
                }
            },
            Ast::Collate { expr, collation } => {
                let value = self.expr(expr, ctx)?;
                if !value.ty.is_string() && value.ty != SqlType::Unknown {
                    return error("42804", format!("collations are not supported by type {}", value.ty));
                }
                let known = ["c", "posix", "default", "ucs_basic", "pg_c_utf8", "c.utf8", "c.utf-8", "binary"];
                if !known.contains(&collation.rsplit('.').next().unwrap_or("").to_lowercase().as_str()) && !known.contains(&collation.to_lowercase().as_str()) {
                    return error("42704", format!("collation \"{collation}\" for encoding \"UTF8\" does not exist"));
                }
                value
            }
            Ast::Default => return error("42601", "DEFAULT is not allowed in this context"),
            Ast::Exists(query) => {
                let query = self.query(query, Some(ctx.frame), ctx.ctes)?;
                Typed::new(self.subquery(SubqueryKind::Exists, query), SqlType::Bool)
            }
            Ast::ScalarSubquery(query) => {
                let query = self.one_column(query, ctx)?;
                let ty = query.columns[0].1.clone();
                Typed::new(self.subquery(SubqueryKind::Scalar, query), ty)
            }
            Ast::ArraySubquery(query) => {
                let query = self.one_column(query, ctx)?;
                let ty = query.columns[0].1.clone();
                let nested = ty.item().cloned();
                let array = if nested.is_some() { ty } else { SqlType::Array(Box::new(ty)) };
                Typed::new(self.subquery(SubqueryKind::Array { nested }, query), array)
            }
            Ast::InSubquery { expr, subquery, negated } => {
                let found = self.in_subquery(expr, subquery, ctx)?;
                Typed::new(if *negated { not(found) } else { found }, SqlType::Bool)
            }
            Ast::QuantifiedSubquery { expr, op, subquery, all } => match (op, all) {
                (BinaryOp::Eq, false) => Typed::new(self.in_subquery(expr, subquery, ctx)?, SqlType::Bool),
                (BinaryOp::Ne, true) => Typed::new(not(self.in_subquery(expr, subquery, ctx)?), SqlType::Bool),
                _ => {
                    let left = self.expr(expr, ctx)?;
                    let query = self.one_column(subquery, ctx)?;
                    let right = Typed::new(Expr::Column(0), query.columns[0].1.clone());
                    let test = self.binary(*op, Typed::new(left.expr.shifted(1), left.ty), right)?;
                    let test = self.truth(test, "ANY/ALL")?;
                    Typed::new(self.subquery(SubqueryKind::Quantified { test, all: *all }, query), SqlType::Bool)
                }
            },
            Ast::Quantified { expr, op, array, all } => self.quantified(expr, *op, array, *all, ctx)?,
        })
    }

    /// `(row).name`
    fn field(&self, row: Typed, name: &str) -> Result<Typed> {
        let fields = match &row.ty {
            SqlType::Row(fields) => fields,
            SqlType::Record => return error("42703", format!("could not identify column \"{name}\" in record data type")),
            ty => {
                return error("42809", format!("column notation .{name} applied to type {ty}, which is not a composite type"));
            }
        };
        let Some(at) = fields.iter().position(|f| f.0 == name) else {
            return error("42703", format!("could not identify column \"{name}\" in record data type"));
        };
        let ty = fields[at].1.clone();
        let at = Typed::new(Expr::Const(Value::Int64(at as i64)), SqlType::Int4);
        let text = self.call("__field", vec![Typed::new(row.expr, SqlType::Text), at])?;
        Ok(Typed::new(self.convert(text, &ty, true)?, ty))
    }

    fn literal(&self, literal: &Literal) -> Result<Typed> {
        let (value, ty) = match literal {
            Literal::Null => (Value::Null, SqlType::Unknown),
            Literal::Bool(b) => (Value::Bool(*b), SqlType::Bool),
            Literal::Int(n) => (Value::Int64(*n), if i32::try_from(*n).is_ok() { SqlType::Int4 } else { SqlType::Int8 }),
            Literal::Number(s) => (crate::cast::parse_plain(s, &SqlType::Numeric(None))?, SqlType::Numeric(None)),
            Literal::String(s) => (Value::Text(s.clone()), SqlType::Unknown),
        };
        Ok(Typed::new(Expr::Const(value), ty))
    }

    // -----------------------------------------------------------------------------------------
    // Names
    // -----------------------------------------------------------------------------------------

    fn column(&self, table: Option<&str>, name: &str, at: At, ctx: &Ctx) -> Result<Typed> {
        let table = table.map(|t| t.rsplit('.').next().unwrap_or(t));
        let mut next = Some(ctx.frame);
        let mut level = 0;
        while let Some(frame) = next {
            if !frame.hidden {
                let column = match table {
                    None => match one_of(frame.visible.iter(), name)? {
                        None => {
                            // Not those of `old` and `new`, which must be named.
                            let is_visible = |r: &&super::Rel| {
                                name == "tableoid" && r.columns.iter().any(|c| frame.visible.iter().any(|v| v.value.expr == c.value.expr))
                            };
                            let mut own: Vec<super::Column> = vec![];
                            for c in frame.rels.iter().filter(is_visible).filter_map(|r| table_oid(r, name)) {
                                // `new` has the same columns as the table itself.
                                if own.iter().all(|o| o.value.expr != c.value.expr) {
                                    own.push(c);
                                }
                            }
                            one_of(own.iter(), name)?.cloned()
                        }
                        found => found.cloned(),
                    },
                    Some(table) => match frame.rels.iter().find(|r| r.name == table) {
                        Some(rel) => match one_of(rel.columns.iter(), name)?.cloned().or_else(|| table_oid(rel, name)) {
                            None => return error("42703", format!("column {table}.{name} does not exist")),
                            found => found,
                        },
                        None => None,
                    },
                };
                if let Some(c) = column {
                    if let Place::Limit(what) = ctx.place {
                        return error("42P10", format!("argument of {what} must not contain variables"));
                    }
                    self.note_column(at, frame, &c.value.expr);
                    return Ok(Typed::new(c.value.expr.clone().shifted(level), c.value.ty.clone()));
                }
                // The name of a table stands for its whole row.
                if let Some(rel) = frame.rels.iter().find(|r| table.is_none() && r.name == name) {
                    let value = |c: &super::Column| Typed::new(c.value.expr.clone().shifted(level), c.value.ty.clone());
                    return Ok(match &rel.columns[..] {
                        // A function that gives single values has these as its rows.
                        [one] if rel.is_value => value(one),
                        all => {
                            let fields = all.iter().map(|c| (c.name.clone(), settled(&c.value.ty))).collect();
                            Typed { ty: SqlType::Row(fields), ..record(all.iter().map(value).collect()) }
                        }
                    });
                }
            }
            level += 1;
            next = frame.parent;
        }
        match table {
            Some(table) => error("42P01", format!("missing FROM-clause entry for table \"{table}\"")),
            None => error("42703", format!("column \"{name}\" does not exist")),
        }
    }

    /// The JSON text of a row that is an argument of a function such as `to_json`.
    pub(super) fn json_row(&self, e: &Ast, ctx: &mut Ctx) -> Result<Option<Typed>> {
        let fields: Vec<(String, Typed)> = match e {
            Ast::Row(items) => {
                let named = items.iter().enumerate().map(|(i, e)| Ok((format!("f{}", i + 1), self.expr(e, ctx)?)));
                named.collect::<Result<_>>()?
            }
            Ast::Column { table: None, name, .. } => {
                let mut next = Some(ctx.frame);
                let mut level = 0;
                loop {
                    let Some(frame) = next else { return Ok(None) };
                    if !frame.hidden {
                        if frame.visible.iter().any(|c| c.name == *name) {
                            return Ok(None);
                        }
                        if let Some(rel) = frame.rels.iter().find(|r| r.name == *name) {
                            let field = |c: &super::Column| {
                                (c.name.clone(), Typed::new(c.value.expr.clone().shifted(level), c.value.ty.clone()))
                            };
                            break rel.columns.iter().map(field).collect();
                        }
                    }
                    level += 1;
                    next = frame.parent;
                }
            }
            _ => return Ok(None),
        };
        // A row of an outer join that has no partner is NULL and not an object.
        let nullable = matches!(e, Ast::Column { .. }) && !fields.is_empty();
        let nulls = fields.iter().map(|(_, v)| Expr::IsNull { expr: Box::new(v.expr.clone()), negated: false }).collect();
        let text = |s: String| Typed::new(Expr::Const(Value::Text(s)), SqlType::Unknown);
        let args = fields.into_iter().flat_map(|(name, value)| [text(name), value]).collect();
        let object = self.call("__json_record", args)?;
        Ok(Some(match nullable {
            true => {
                let whens = vec![(connect(nulls, true), Expr::Const(Value::Null))];
                Typed::new(Expr::Case { whens, otherwise: Box::new(object.expr) }, object.ty)
            }
            false => object,
        }))
    }

    // -----------------------------------------------------------------------------------------
    // Operators
    // -----------------------------------------------------------------------------------------

    /// A call of an operator or a plain function with these arguments.
    pub(crate) fn call(&self, name: &str, args: Vec<Typed>) -> Result<Typed> {
        let given: Vec<SqlType> = args.iter().map(|a| a.ty.clone()).collect();
        let resolved = func::resolve(name, &given)?;
        self.bound(resolved, args)
    }

    fn bound(&self, resolved: Resolved, args: Vec<Typed>) -> Result<Typed> {
        let Resolved { function, args: types, ret } = resolved;
        if !matches!(function.kind, Kind::Scalar { .. }) {
            return error("42809", format!("{} is not a plain function", function.name));
        }
        let args = self.converted(args, &types)?;
        let call = Expr::Call(Box::new(Call { function: FunctionRef(function), args, types, ret: ret.clone() }));
        Ok(Typed::new(self.fold(call, function.volatility == Volatility::Immutable), ret))
    }

    fn converted(&self, args: Vec<Typed>, types: &[SqlType]) -> Result<Vec<Expr>> {
        args.into_iter().zip(types).map(|(a, ty)| self.convert(a, ty, false)).collect()
    }

    pub(crate) fn binary(&self, op: BinaryOp, left: Typed, right: Typed) -> Result<Typed> {
        match (op, comparison(op)) {
            (_, Some(op)) => self.compare(op, left, right),
            (BinaryOp::And | BinaryOp::Or, _) => {
                let parts = vec![self.truth(left, symbol(op))?, self.truth(right, symbol(op))?];
                Ok(Typed::new(connect(parts, op == BinaryOp::And), SqlType::Bool))
            }
            (BinaryOp::IsDistinct | BinaryOp::IsNotDistinct, _) => {
                Ok(Typed::new(self.distinct(left, right, op == BinaryOp::IsNotDistinct)?, SqlType::Bool))
            }
            _ => self.call(symbol(op), vec![left, right]),
        }
    }

    /// The type in which two values are compared.
    fn comparable(&self, left: &SqlType, right: &SqlType, symbol: &str) -> Result<SqlType> {
        let missing = || DovetailError::sql("42883", format!("operator does not exist: {} {symbol} {}", left.base(), right.base()));
        match (left, right) {
            (SqlType::InternalChar, ty) | (ty, SqlType::InternalChar) if ty.is_string() => return Ok(SqlType::Text),
            (SqlType::Xid, ty) | (ty, SqlType::Xid) => {
                let is_known = ty.is_integer() || matches!(ty, SqlType::Xid | SqlType::Unknown);
                return if is_known && matches!(symbol, "=" | "<>") { Ok(SqlType::Int8) } else { Err(missing()) };
            }
            // Blanks at the end do not count on both sides, see [`Self::comparand`].
            (SqlType::Char(_), SqlType::Char(_) | SqlType::Varchar(_) | SqlType::Unknown) | (SqlType::Varchar(_) | SqlType::Unknown, SqlType::Char(_)) => {
                return Ok(SqlType::Char(None));
            }
            _ => {}
        }
        let common = common_type([left, right], symbol).map_err(|_| missing())?.base();
        Ok(match common {
            SqlType::Json | SqlType::JsonPath | SqlType::Void | SqlType::NodeTree | SqlType::AclItem => return Err(missing()),
            // PostgreSQL has an order for these, which nobody needs.
            ty @ (SqlType::TsVector | SqlType::TsQuery) if !matches!(symbol, "=" | "<>") => {
                return Err(DovetailError::unsupported(format!("the order of values of type {ty}")));
            }
            // There are no operators for `varchar`, so a parameter next to one is a `text`.
            SqlType::Char(_) | SqlType::Varchar(_) => SqlType::Text,
            other => other,
        })
    }

    /// Converts a value, or an array of them, to what [`Self::comparable`] gives. A `char(n)` is compared as a
    /// text without the blanks at its end.
    fn comparand(&self, value: Typed, ty: &SqlType) -> Result<Expr> {
        let (blank, text) = match ty {
            SqlType::Char(_) => (SqlType::Char(None), SqlType::Text),
            SqlType::Array(item) if matches!(**item, SqlType::Char(_)) => {
                (SqlType::Array(Box::new(SqlType::Char(None))), SqlType::Array(Box::new(SqlType::Text)))
            }
            ty => return self.convert(value, ty, false),
        };
        let is_char = match &value.ty {
            SqlType::Array(item) => matches!(**item, SqlType::Char(_)),
            ty => matches!(ty, SqlType::Char(_)),
        };
        let value = if is_char { value } else { Typed::new(self.convert(value, &blank, false)?, blank) };
        self.convert(value, &text, false)
    }

    fn comparable_pair(&self, left: Typed, right: Typed, symbol: &str) -> Result<(Expr, Expr)> {
        let ty = self.comparable(&left.ty, &right.ty, symbol)?;
        Ok((self.comparand(left, &ty)?, self.comparand(right, &ty)?))
    }

    pub(crate) fn compare(&self, op: CompareOp, left: Typed, right: Typed) -> Result<Typed> {
        let (left, right) = self.comparable_pair(left, right, op.symbol())?;
        let compared = Expr::Compare { op, left: Box::new(left), right: Box::new(right) };
        Ok(Typed::new(self.fold(compared, true), SqlType::Bool))
    }

    fn distinct(&self, left: Typed, right: Typed, negated: bool) -> Result<Expr> {
        let (left, right) = self.comparable_pair(left, right, "=")?;
        Ok(self.fold(Expr::Distinct { left: Box::new(left), right: Box::new(right), negated }, true))
    }

    fn row_pairs(&self, left: &[Ast], right: &[Ast], ctx: &mut Ctx) -> Result<Vec<(Typed, Typed)>> {
        if left.len() != right.len() {
            return error("42601", "unequal number of entries in row expressions");
        }
        left.iter().zip(right).map(|(l, r)| Ok((self.expr(l, ctx)?, self.expr(r, ctx)?))).collect()
    }

    fn comparison(&self, op: CompareOp, left: &Ast, right: &Ast, ctx: &mut Ctx) -> Result<Typed> {
        if let (Ast::Row(left), Ast::ScalarSubquery(query)) = (left, right) {
            if op == CompareOp::Eq {
                let left = left.iter().map(|e| self.expr(e, ctx)).collect::<Result<Vec<_>>>()?;
                return Ok(Typed::new(self.in_query(left, query, ctx)?, SqlType::Bool));
            }
        }
        let (Ast::Row(left), Ast::Row(right)) = (left, right) else {
            let (left, right) = (self.expr(left, ctx)?, self.expr(right, ctx)?);
            return self.compare(op, left, right);
        };
        let pairs = self.row_pairs(left, right, ctx)?;
        Ok(Typed::new(self.compare_rows(op, pairs)?, SqlType::Bool))
    }

    fn compare_rows(&self, op: CompareOp, pairs: Vec<(Typed, Typed)>) -> Result<Expr> {
        if matches!(op, CompareOp::Eq | CompareOp::Ne) {
            let parts = pairs.into_iter().map(|(l, r)| Ok(self.compare(op, l, r)?.expr)).collect::<Result<_>>()?;
            return Ok(connect(parts, op == CompareOp::Eq));
        }
        // The first pair that is not equal decides: `a < c OR a = c AND b < d`
        let strict = if matches!(op, CompareOp::Lt | CompareOp::Le) { CompareOp::Lt } else { CompareOp::Gt };
        let mut result = None;
        for (l, r) in pairs.into_iter().rev() {
            result = Some(match result {
                None => self.compare(op, l, r)?.expr,
                Some(rest) => {
                    let first = self.compare(strict, l.clone(), r.clone())?.expr;
                    connect(vec![first, connect(vec![self.compare(CompareOp::Eq, l, r)?.expr, rest], true)], false)
                }
            });
        }
        result.ok_or_else(|| DovetailError::sql("0A000", "cannot compare rows of zero length"))
    }

    fn in_list(&self, expr: &Ast, list: &[Ast], ctx: &mut Ctx) -> Result<Expr> {
        if let Ast::Row(left) = expr {
            let mut parts = vec![];
            for item in list {
                let Ast::Row(right) = item else { return error("42883", "operator does not exist: record = unknown") };
                let pairs = self.row_pairs(left, right, ctx)?;
                parts.push(self.compare_rows(CompareOp::Eq, pairs)?);
            }
            return Ok(connect(parts, false));
        }
        let value = self.expr(expr, ctx)?;
        let items = list.iter().map(|e| self.expr(e, ctx)).collect::<Result<Vec<_>>>()?;
        if let [item] = &items[..] {
            return Ok(self.compare(CompareOp::Eq, value, item.clone())?.expr);
        }
        if matches!(value.ty, SqlType::Char(_)) || items.iter().any(|i| matches!(i.ty, SqlType::Char(_))) {
            // Values without columns make an array, whose type also depends on the left side. All others are
            // compared one by one.
            let (mut single, mut fixed): (Vec<_>, Vec<_>) = items.into_iter().partition(|i| i.expr.any(&mut |e, _| matches!(e, Expr::Column(_) | Expr::Outer { .. })));
            let is_text = fixed.iter().all(|i| i.ty.is_string() || i.ty == SqlType::Unknown);
            if fixed.len() < 2 || !is_text {
                single.append(&mut fixed);
            }
            let mut parts = single.into_iter().map(|i| Ok(self.compare(CompareOp::Eq, value.clone(), i)?.expr)).collect::<Result<Vec<_>>>()?;
            if !fixed.is_empty() {
                let item = common_type(std::iter::once(&value.ty).chain(fixed.iter().map(|i| &i.ty)), "IN")?;
                let ty = self.comparable(&value.ty, &item, "=")?;
                let items = fixed.into_iter().map(|i| self.comparand(Typed::new(self.convert(i, &item, false)?, item.clone()), &ty)).collect::<Result<_>>()?;
                parts.push(self.in_items(self.comparand(value, &ty)?, items));
            }
            return Ok(connect(parts, false));
        }
        let mut ty = value.ty.clone();
        for item in &items {
            ty = self.comparable(&ty, &item.ty, "=")?;
        }
        let items = items.into_iter().map(|i| self.convert(i, &ty, false)).collect::<Result<Vec<_>>>()?;
        Ok(self.in_items(self.convert(value, &ty, false)?, items))
    }

    fn in_items(&self, expr: Expr, items: Vec<Expr>) -> Expr {
        /// Shorter lists are searched one by one.
        const SET: usize = 9;
        let id = (items.len() >= SET && items.iter().all(Expr::is_fixed)).then(|| self.id());
        self.fold(Expr::InList { expr: Box::new(expr), items, id }, id.is_none())
    }

    /// Uses a value several times, but evaluates it only once if that matters.
    fn once(&self, value: Typed, body: impl FnOnce(&Self, Typed, usize) -> Result<Typed>) -> Result<Typed> {
        if value.expr.is_small() && !value.expr.is_volatile() && !value.expr.has_subquery() {
            return body(self, value, 0);
        }
        let inner = body(self, Typed::new(Expr::Column(0), value.ty.clone()), 1)?;
        Ok(Typed::new(Expr::Let { value: Box::new(value.expr), body: Box::new(inner.expr) }, inner.ty))
    }

    fn between(&self, expr: &Ast, low: &Ast, high: &Ast, symmetric: bool, ctx: &mut Ctx) -> Result<Expr> {
        let (value, low, high) = (self.expr(expr, ctx)?, self.expr(low, ctx)?, self.expr(high, ctx)?);
        let result = self.once(value, |this, value, by| {
            let (low, high) = (Typed::new(low.expr.shifted(by), low.ty), Typed::new(high.expr.shifted(by), high.ty));
            let inside = |low: &Typed, high: &Typed| -> Result<Expr> {
                let above = this.compare(CompareOp::Ge, value.clone(), low.clone())?.expr;
                let below = this.compare(CompareOp::Le, value.clone(), high.clone())?.expr;
                Ok(connect(vec![above, below], true))
            };
            let found = match symmetric {
                true => connect(vec![inside(&low, &high)?, inside(&high, &low)?], false),
                false => inside(&low, &high)?,
            };
            Ok(Typed::new(found, SqlType::Bool))
        });
        Ok(result?.expr)
    }

    fn quantified(&self, expr: &Ast, op: BinaryOp, array: &Ast, all: bool, ctx: &mut Ctx) -> Result<Typed> {
        let left = self.expr(expr, ctx)?;
        let array = self.expr(array, ctx)?;
        // A literal or parameter gets its type from the left side.
        let item = match &array.ty {
            SqlType::Array(item) | SqlType::Vector(item) => (**item).clone(),
            SqlType::Unknown if left.ty == SqlType::Unknown => SqlType::Text,
            SqlType::Unknown => left.ty.base(),
            _ => return error("42809", "op ANY/ALL (array) requires array on right side"),
        };
        let array_type = SqlType::Array(Box::new(item.clone()));
        let array = Typed::new(self.convert(array, &array_type, false)?, array_type);
        if matches!((op, all), (BinaryOp::Eq, false) | (BinaryOp::Ne, true)) {
            let ty = self.comparable(&left.ty, &item, "=")?;
            let expr = Box::new(self.comparand(left, &ty)?);
            let array = Box::new(self.comparand(array, &SqlType::Array(Box::new(ty.clone())))?);
            let ty = if matches!(ty, SqlType::Char(_)) { SqlType::Text } else { ty };
            let id = array.is_fixed().then(|| self.id());
            let found = Expr::InArray { expr, array, item: ty, id };
            return Ok(Typed::new(if all { not(found) } else { found }, SqlType::Bool));
        }
        let test = self.binary(op, Typed::new(Expr::Column(0), left.ty.clone()), Typed::new(Expr::Column(1), item.clone()))?;
        if test.ty != SqlType::Bool {
            return error("42809", "op ANY/ALL (array) requires operator to yield boolean");
        }
        let left = match left.ty {
            SqlType::Unknown => self.convert(left, &item, false)?,
            _ => left.expr,
        };
        let found = Expr::Quantified { left: Box::new(left), array: Box::new(array.expr), item, test: Box::new(test.expr), all };
        Ok(Typed::new(found, SqlType::Bool))
    }

    // -----------------------------------------------------------------------------------------
    // Subqueries
    // -----------------------------------------------------------------------------------------

    fn subquery(&self, kind: SubqueryKind, query: Query) -> Expr {
        Expr::Subquery(Box::new(Subquery { id: self.id(), kind, plan: query.plan, outer: vec![], cached: false }))
    }

    fn one_column(&self, query: &SelectStmt, ctx: &Ctx) -> Result<Query> {
        let mut query = self.query(query, Some(ctx.frame), ctx.ctes)?;
        if query.columns.len() != 1 {
            return error("42601", "subquery must return only one column");
        }
        self.settle(&mut query)?;
        Ok(query)
    }

    fn in_subquery(&self, expr: &Ast, query: &SelectStmt, ctx: &mut Ctx) -> Result<Expr> {
        let left = match expr {
            Ast::Row(items) => items.iter().map(|e| self.expr(e, ctx)).collect::<Result<Vec<_>>>()?,
            other => vec![self.expr(other, ctx)?],
        };
        self.in_query(left, query, ctx)
    }

    fn in_query(&self, left: Vec<Typed>, query: &SelectStmt, ctx: &mut Ctx) -> Result<Expr> {
        let mut query = self.query(query, Some(ctx.frame), ctx.ctes)?;
        if query.columns.len() != left.len() {
            let many = if query.columns.len() > left.len() { "many" } else { "few" };
            return error("42601", format!("subquery has too {many} columns"));
        }
        let mut values = vec![];
        for (i, value) in left.into_iter().enumerate() {
            // A literal in a query of its own is a `text`.
            let is_literal = query.columns[i].1 == SqlType::Unknown && matches!(value.ty, SqlType::Char(_));
            let ty = self.comparable(&value.ty, if is_literal { &SqlType::Text } else { &query.columns[i].1 }, "=")?;
            values.push(self.comparand(value, &ty)?);
            if matches!(ty, SqlType::Char(_)) {
                if !matches!(query.columns[i].1, SqlType::Char(_)) {
                    self.set_output(&mut query, i, &ty)?;
                }
                self.set_output(&mut query, i, &SqlType::Text)?;
            } else {
                self.set_output(&mut query, i, &ty)?;
            }
        }
        Ok(self.subquery(SubqueryKind::In(values), query))
    }

    // -----------------------------------------------------------------------------------------
    // CASE, arrays, functions with a syntax of their own
    // -----------------------------------------------------------------------------------------

    /// Converts all values to the type that they have in common.
    fn unified(&self, values: Vec<Typed>, what: &str) -> Result<(Vec<Expr>, SqlType)> {
        let ty = common_type(values.iter().map(|v| &v.ty), what)?;
        let values = values.into_iter().map(|v| self.convert(v, &ty, false)).collect::<Result<_>>()?;
        Ok((values, ty))
    }

    fn case(&self, operand: Option<&Ast>, whens: &[(Ast, Ast)], otherwise: Option<&Ast>, ctx: &mut Ctx) -> Result<Typed> {
        let sets = ctx.found.sets.len();
        let operand = operand.map(|e| self.expr(e, ctx)).transpose()?;
        let mut conditions = vec![];
        let mut values = vec![];
        for (when, then) in whens {
            conditions.push(self.expr(when, ctx)?);
            values.push(self.expr(then, ctx)?);
        }
        values.push(otherwise.map_or(Ok(Typed::new(Expr::Const(Value::Null), SqlType::Unknown)), |e| self.expr(e, ctx))?);
        if ctx.found.sets.len() > sets {
            return error("0A000", "set-returning functions are not allowed in CASE");
        }
        // The type of ELSE comes first.
        values.rotate_right(1);
        let (mut values, ty) = self.unified(values, "CASE")?;
        values.rotate_left(1);
        let build = |conditions: Vec<Expr>, mut values: Vec<Expr>| {
            let otherwise = Box::new(values.pop().unwrap());
            let mut whens: Vec<(Expr, Expr)> = conditions.into_iter().zip(values).filter(|(when, _)| *when != truth(false)).collect();
            // Nothing comes after a condition that is always true.
            if let Some(at) = whens.iter().position(|(when, _)| *when == truth(true)) {
                let otherwise = whens.swap_remove(at).1;
                whens.truncate(at);
                return Expr::Case { whens, otherwise: Box::new(otherwise) };
            }
            Expr::Case { whens, otherwise }
        };
        let result = match operand {
            None => {
                let conditions = conditions.into_iter().map(|c| self.truth(c, "CASE/WHEN")).collect::<Result<_>>()?;
                Typed::new(build(conditions, values), ty)
            }
            Some(operand) => self.once(operand, |this, operand, by| {
                let equal = |c: Typed| {
                    let mut operand = operand.clone();
                    if operand.ty == SqlType::Unknown && matches!(c.ty, SqlType::Char(_)) {
                        operand = Typed::new(this.convert(operand, &SqlType::Text, false)?, SqlType::Text);
                    }
                    Ok(this.compare(CompareOp::Eq, operand, Typed::new(c.expr.shifted(by), c.ty))?.expr)
                };
                let conditions = conditions.into_iter().map(equal).collect::<Result<_>>()?;
                Ok(Typed::new(build(conditions, values.into_iter().map(|v| v.shifted(by)).collect()), ty))
            })?,
        };
        Ok(match result.expr {
            Expr::Case { whens, otherwise } if whens.is_empty() => Typed::new(*otherwise, result.ty),
            _ => result,
        })
    }

    fn array(&self, items: &[Ast], item: Option<&SqlType>, ctx: &mut Ctx) -> Result<Typed> {
        if items.is_empty() && item.is_none() {
            return error("42P18", "cannot determine type of empty array");
        }
        let values = items
            .iter()
            .map(|e| match (e, item) {
                (Ast::Array(inner), Some(_)) => self.array(inner, item, ctx),
                _ => self.expr(e, ctx),
            })
            .collect::<Result<Vec<_>>>()?;
        let is_nested = values.iter().any(|v| v.ty.item().is_some());
        if let (Some(item), false) = (item, is_nested) {
            let known = values.iter().all(|v| v.ty == SqlType::Unknown);
            if known {
                let items = values.into_iter().map(|v| self.convert(v, item, true)).collect::<Result<_>>()?;
                let array = Expr::Array { items, item: item.clone(), nested: false };
                return Ok(Typed::new(self.fold(array, true), SqlType::Array(Box::new(item.clone()))));
            }
        }
        let (items, ty) = self.unified(values, "ARRAY")?;
        let (item, nested) = match &ty {
            SqlType::Array(item) => ((**item).clone(), true),
            _ => (ty.base(), false),
        };
        let array = self.fold(Expr::Array { items, item: item.clone(), nested }, true);
        Ok(Typed::new(array, SqlType::Array(Box::new(item))))
    }

    fn subscript(&self, e: &Ast, ctx: &mut Ctx) -> Result<Typed> {
        // `a[1][2:3]` is one operation on `a`.
        let mut parts: Vec<(Option<&Ast>, Option<&Ast>, bool)> = vec![];
        let mut base = e;
        while let Ast::Subscript { expr, .. } | Ast::Slice { expr, .. } = base {
            match base {
                Ast::Subscript { index, .. } => {
                    parts.push((None, Some(index), false));
                }
                Ast::Slice { low, high, .. } => parts.push((low.as_deref(), high.as_deref(), true)),
                _ => {}
            }
            base = expr;
        }
        parts.reverse();
        let array = self.expr(base, ctx)?;
        if array.ty == SqlType::Jsonb {
            let mut value = array;
            for (_, index, is_slice) in parts {
                let Some(index) = index.filter(|_| !is_slice) else {
                    return error("42804", "jsonb subscript does not support slices");
                };
                let index = self.expr(index, ctx)?;
                value = self.call("->", vec![value, index])?;
            }
            return Ok(value);
        }
        let (SqlType::Array(item) | SqlType::Vector(item)) = &array.ty else {
            return error("42804", format!("cannot subscript type {} because it does not support subscripting", array.ty));
        };
        let item = (**item).clone();
        let mut index = |e: Option<&Ast>| -> Result<Option<Expr>> {
            let Some(e) = e else { return Ok(None) };
            let value = self.expr(e, ctx)?;
            match value.ty {
                SqlType::Int2 | SqlType::Int4 | SqlType::Unknown => self.convert(value, &SqlType::Int4, false).map(Some),
                _ => self.cast(value, &SqlType::Int4, CastKind::Assignment).map(Some),
            }
        };
        let has_slice = parts.iter().any(|p| p.2);
        let mut bounds = vec![];
        for (low, high, is_slice) in parts {
            let low = match has_slice && !is_slice {
                true => Some(Expr::Const(Value::Int64(1))),
                false => index(low)?,
            };
            bounds.push((low, index(high)?));
        }
        let array_expr = Box::new(array.expr);
        Ok(match has_slice {
            true => {
                let ty = SqlType::Array(Box::new(item.clone()));
                Typed::new(self.fold(Expr::Slice { array: array_expr, item, bounds }, true), ty)
            }
            false => {
                let indexes = bounds.into_iter().filter_map(|b| b.1).collect();
                Typed::new(self.fold(Expr::Subscript { array: array_expr, item: item.clone(), indexes }, true), item)
            }
        })
    }

    fn function(&self, call: &FunctionCall, ctx: &mut Ctx) -> Result<Typed> {
        let name = call.name.as_str();
        let plain = |this: &Self, ctx: &mut Ctx| call.args.iter().map(|e| this.expr(e, ctx)).collect::<Result<Vec<_>>>();
        match name {
            "coalesce" | "greatest" | "least" if !call.args.is_empty() => {
                let values = plain(self, ctx)?;
                let (mut items, ty) = self.unified(values, &name.to_uppercase())?;
                if name == "coalesce" {
                    items.retain(|e| *e != Expr::Const(Value::Null));
                    return Ok(match items.len() {
                        0 => Typed::new(Expr::Const(Value::Null), ty),
                        1 => Typed::new(items.remove(0), ty),
                        _ => Typed::new(self.fold(Expr::Coalesce(items), true), ty),
                    });
                }
                check_sortable(&ty)?;
                return Ok(Typed::new(self.fold(Expr::Extreme { items, greatest: name == "greatest", blanks: matches!(ty, SqlType::Char(_)) }, true), ty));
            }
            "nullif" if call.args.len() == 2 => {
                let mut values = plain(self, ctx)?;
                let (second, mut first) = (values.pop().unwrap(), values.pop().unwrap());
                // The result has the type in which the first one is compared.
                let ty = match (&first.ty, &second.ty) {
                    (SqlType::Char(_), SqlType::Char(_) | SqlType::Varchar(_) | SqlType::Unknown) => first.ty.clone(),
                    (SqlType::Varchar(_) | SqlType::Unknown, SqlType::Char(_)) => SqlType::Char(None),
                    (SqlType::Name, _) | (SqlType::Unknown, SqlType::Name) => SqlType::Name,
                    (SqlType::Unknown, _) => SqlType::Text,
                    (first, _) if first.is_string() => SqlType::Text,
                    (first, _) => first.clone(),
                };
                if first.ty != ty {
                    first = Typed::new(self.convert(first, &ty, false)?, ty);
                }
                return self.once(first, |this, first, by| {
                    let equal = this.compare(CompareOp::Eq, first.clone(), Typed::new(second.expr.shifted(by), second.ty))?;
                    let whens = vec![(equal.expr, Expr::Const(Value::Null))];
                    Ok(Typed::new(this.fold(Expr::Case { whens, otherwise: Box::new(first.expr) }, true), first.ty))
                });
            }
            "__is_json" => {
                let mut values = plain(self, ctx)?;
                let ty = &values[0].ty;
                if *ty == SqlType::Bytea {
                    values[0] = self.utf8(values[0].clone())?;
                } else if !ty.is_string() && !matches!(ty, SqlType::Json | SqlType::Jsonb | SqlType::Unknown) {
                    return error("42804", format!("cannot use type {ty} in IS JSON predicate"));
                }
                return self.call(name, values);
            }
            "merge_action" if call.args.is_empty() => {
                return self.column(Some(MERGE_ACTION), "action", At::NOWHERE, ctx).or_else(|_| {
                    error("42601", "MERGE_ACTION() can only be used in the RETURNING list of a MERGE command")
                });
            }
            "grouping" => {
                if !matches!(ctx.place, Place::Select | Place::Having) {
                    return error("42803", "grouping operations are not allowed here");
                }
                let args = plain(self, ctx)?.into_iter().map(|t| t.expr).collect();
                ctx.found.groupings.push(args);
                return Ok(Typed::new(Expr::Grouping { column: ctx.found.groupings.len() - 1, values: vec![] }, SqlType::Int4));
            }
            _ => {}
        }
        let is_aggregate = func::named(name).iter().any(|f| matches!(f.kind, Kind::Aggregate(_)));
        if !is_aggregate && call.over.is_none() {
            for (used, what) in [(call.filter.is_some(), "FILTER"), (call.distinct, "DISTINCT"), (!call.order_by.is_empty(), "ORDER BY")] {
                if used && func::exists(name) {
                    return error("42809", format!("{what} specified, but {name} is not an aggregate function"));
                }
            }
        }
        // What may stand in the arguments depends on the kind of function.
        let place = ctx.place;
        ctx.place = match (is_aggregate, &call.over) {
            (_, Some(_)) => match place {
                Place::Select => Place::Window,
                Place::Window => return error("42P20", "window function calls cannot be nested"),
                _ => return error("42P20", format!("window functions are not allowed in {}", place.name())),
            },
            (true, None) => match place {
                Place::Select | Place::Having | Place::Window => Place::Aggregate,
                Place::Aggregate => return error("42803", "aggregate function calls cannot be nested"),
                _ => return error("42803", format!("aggregate functions are not allowed in {}", place.name())),
            },
            (false, None) => place,
        };
        let result = self.function_in(call, is_aggregate, ctx);
        ctx.place = place;
        result
    }

    fn function_in(&self, call: &FunctionCall, is_aggregate: bool, ctx: &mut Ctx) -> Result<Typed> {
        let name = call.name.as_str();
        let mut args = vec![];
        let sets = ctx.found.sets.len();
        for e in &call.args {
            let row = if is_json_builder(name) { self.json_row(e, ctx)? } else { None };
            args.push(match row {
                Some(row) => row,
                None => self.expr(e, ctx)?,
            });
        }
        if call.variadic {
            // The array holds the last arguments.
            let last = args.pop();
            match last {
                Some(Typed { expr: Expr::Array { items, item, nested: false }, .. }) => {
                    args.extend(items.into_iter().map(|e| Typed::new(e, item.clone())));
                }
                Some(Typed { expr: Expr::Const(Value::Array(bytes)), ty: SqlType::Array(item) }) => {
                    let array = crate::array::Array::read(&bytes, &item)?;
                    args.extend(array.items.into_iter().map(|v| Typed::new(Expr::Const(v), (*item).clone())));
                }
                _ => return Err(DovetailError::unsupported("VARIADIC with an array that is not constant")),
            }
        }
        let filter = call.filter.as_ref().map(|e| self.condition(e, ctx, "FILTER")).transpose()?;
        let mut order = vec![];
        for item in &call.order_by {
            let typed = self.expr(&item.expr, ctx)?;
            if call.within_group {
                args.push(typed.clone());
            }
            check_sortable(&typed.ty)?;
            order.push((typed, item));
        }
        // This one counts the blanks at the end of a `char(n)`, too.
        if let ("octet_length", [Typed { ty: ty @ SqlType::Char(_), .. }]) = (name, &mut args[..]) {
            *ty = SqlType::Text;
        }
        let given: Vec<SqlType> = args.iter().map(|a| a.ty.clone()).collect();
        let resolved = match func::resolve(name, &given) {
            Ok(resolved) => resolved,
            // `date(x)` is a cast if there is no such function.
            Err(e) => match (&args[..], SqlType::from_name(name)) {
                ([value], Some(ty)) if !call.star && call.over.is_none() => {
                    return Ok(Typed::new(self.cast(value.clone(), &ty, CastKind::Explicit)?, ty));
                }
                ([value], None) if !call.star && call.over.is_none() && !func::exists(name) => {
                    let ty = self.db.type_named(name).map_err(|_| e)?;
                    return Ok(Typed::new(self.cast(value.clone(), &ty, CastKind::Explicit)?, ty));
                }
                _ => return Err(e),
            },
        };
        if ctx.found.sets.len() > sets && !matches!(resolved.function.kind, Kind::Scalar { .. }) {
            let what = if is_aggregate { "aggregate function calls cannot contain set-returning function calls" } else { "nested set-returning functions" };
            return error("0A000", what);
        }
        match (&resolved.function.kind, &call.over) {
            (Kind::Scalar { .. }, None) => self.bound(resolved, args),
            (Kind::Set { .. }, None) => {
                if ctx.place != Place::Select {
                    return error("0A000", format!("set-returning functions are not allowed in {}", ctx.place.name()));
                }
                let mut columns = resolved.function.columns(&resolved);
                if columns.is_empty() {
                    return error("0A000", "function returning record called in context that cannot accept type record");
                }
                let ty = if columns.len() == 1 { columns[0].1.clone() } else { SqlType::Row(columns.clone()) };
                let args = self.converted(args, &resolved.args)?;
                columns.shrink_to_fit();
                ctx.found.sets.push(SetCall { function: FunctionRef(resolved.function), args, types: resolved.args, ret: resolved.ret, columns });
                Ok(Typed::new(Expr::SetRef(ctx.found.sets.len() - 1), ty))
            }
            (Kind::Aggregate(kind), None) => {
                let kind = *kind;
                if call.star && kind != Aggregate::CountAll {
                    return error("42883", format!("function {name}() does not exist"));
                }
                if kind.is_ordered_set() != call.within_group {
                    return match call.within_group {
                        true => error("42809", format!("{name} is not an ordered-set aggregate, so it cannot have WITHIN GROUP")),
                        false => error("42809", format!("WITHIN GROUP is required for ordered-set aggregate {name}")),
                    };
                }
                let mut args = self.converted(args, &resolved.args)?;
                if call.distinct && kind == Aggregate::Count {
                    args = args.into_iter().zip(&resolved.args).map(|(a, ty)| self.sortable(Typed::new(a, ty.clone()))).collect::<Result<_>>()?;
                }
                self.check_level(&args, name, ctx)?;
                let mut keys: Vec<SortKey> = vec![];
                if kind.is_ordered_set() {
                    let item = order[0].1;
                    keys.push(sort_key(args[args.len() - 1].clone(), item));
                } else if kind.uses_order() {
                    keys = order.into_iter().map(|(typed, item)| {
                        // With DISTINCT these must be among the arguments.
                        let key = if call.distinct { self.settled(typed)? } else { self.sortable(typed)? };
                        Ok(sort_key(key, item))
                    }).collect::<Result<_>>()?;
                    if call.distinct {
                        if keys.iter().any(|k| !args.contains(&k.expr)) {
                            return error("42P10", "in an aggregate with DISTINCT, ORDER BY expressions must appear in argument list");
                        }
                        for arg in args.iter().filter(|a| !matches!(a, Expr::Const(_))) {
                            if !keys.iter().any(|k| k.expr == *arg) {
                                keys.push(SortKey { expr: arg.clone(), descending: false, nulls_first: false });
                            }
                        }
                        for key in &mut keys {
                            if let Some(i) = args.iter().position(|a| *a == key.expr) {
                                key.expr = self.sortable(Typed::new(key.expr.clone(), resolved.args[i].clone()))?;
                            }
                        }
                    }
                }
                if call.distinct {
                    if call.star {
                        return error("42601", "DISTINCT is not allowed with *");
                    }
                    resolved.args.iter().try_for_each(check_groupable)?;
                }
                let aggregate = AggregateCall {
                    kind,
                    args,
                    types: resolved.args,
                    ret: resolved.ret.clone(),
                    distinct: call.distinct && !kind.ignores_repetition(),
                    order: keys,
                    filter,
                };
                let known = &mut ctx.found.aggregates;
                let at = known.iter().position(|a| *a == aggregate).unwrap_or_else(|| {
                    known.push(aggregate);
                    known.len() - 1
                });
                Ok(Typed::new(Expr::AggregateRef(at), resolved.ret))
            }
            (Kind::Window(_), None) => error("42P20", format!("window function {name} requires an OVER clause")),
            (Kind::Aggregate(_) | Kind::Window(_), Some(spec)) => {
                if call.distinct {
                    return error("0A000", "DISTINCT is not implemented for window functions");
                }
                if !call.order_by.is_empty() {
                    return error("0A000", "aggregate ORDER BY is not implemented for window functions");
                }
                let kind = match &resolved.function.kind {
                    Kind::Aggregate(kind) => WindowKind::Aggregate(*kind),
                    Kind::Window(_) if filter.is_some() => {
                        return error("0A000", "FILTER is not implemented for non-aggregate window functions");
                    }
                    Kind::Window(kind) => WindowKind::Function(*kind),
                    _ => unreachable!(),
                };
                let args = self.converted(args, &resolved.args)?;
                let window = self.window(spec, ctx)?;
                let windows = &mut ctx.found.windows;
                let window = windows.iter().position(|w| *w == window).unwrap_or_else(|| {
                    windows.push(window);
                    windows.len() - 1
                });
                ctx.found.window_calls.push(WindowCall { kind, args, types: resolved.args, ret: resolved.ret.clone(), filter, window });
                Ok(Typed::new(Expr::WindowRef(ctx.found.window_calls.len() - 1), resolved.ret))
            }
            (_, Some(_)) => error("42809", format!("OVER specified, but {name} is not a window function nor an aggregate function")),
        }
    }

    /// An aggregate over columns of the query around belongs to that query, which is not supported.
    fn check_level(&self, args: &[Expr], name: &str, ctx: &Ctx) -> Result<()> {
        let (mut own, mut outer) = (false, false);
        for arg in args {
            own |= arg.uses_row();
            arg.outer_columns(&mut |_, _| outer = true);
        }
        if outer && !own && ctx.frame.parent.is_some() {
            return Err(DovetailError::unsupported(format!("the aggregate {name} over columns of an outer query")));
        }
        Ok(())
    }

    fn settled(&self, typed: Typed) -> Result<Expr> {
        match typed.ty {
            SqlType::Unknown => self.convert(typed, &SqlType::Text, false),
            _ => Ok(typed.expr),
        }
    }

    /// A value whose order and equality are those of its type: without the blanks at the end of a `char(n)`.
    pub(super) fn sortable(&self, typed: Typed) -> Result<Expr> {
        match typed.ty {
            SqlType::Char(_) => self.convert(typed, &SqlType::Text, false),
            _ => self.settled(typed),
        }
    }

    /// A value that is the same for all that are equal. This is the one
    /// without blanks at the end. With a fixed length all have the same number.
    pub(super) fn groupable(&self, expr: Expr, ty: &SqlType) -> Result<Expr> {
        match ty {
            SqlType::Char(None) => self.convert(Typed::new(expr, SqlType::Char(None)), &SqlType::Text, false),
            _ => Ok(expr),
        }
    }

    fn window(&self, spec: &WindowSpec, ctx: &mut Ctx) -> Result<Window> {
        // Windows of the WINDOW clause can build on each other.
        let mut spec = spec.clone();
        let mut steps = 0;
        while let Some(base) = spec.base.take() {
            let Some((_, found)) = ctx.windows.iter().find(|w| w.0 == base) else {
                return error("42704", format!("window \"{base}\" does not exist"));
            };
            let is_alone = spec.partition_by.is_empty() && spec.order_by.is_empty() && spec.frame.is_none();
            if !spec.partition_by.is_empty() {
                return error("42P20", format!("cannot override PARTITION BY clause of window \"{base}\""));
            }
            if !spec.order_by.is_empty() && !found.order_by.is_empty() {
                return error("42P20", format!("cannot override ORDER BY clause of window \"{base}\""));
            }
            if found.frame.is_some() && !is_alone {
                return error("42P20", format!("cannot copy window \"{base}\" because it has a frame clause"));
            }
            spec.partition_by.clone_from(&found.partition_by);
            if spec.order_by.is_empty() {
                spec.order_by.clone_from(&found.order_by);
            }
            if is_alone {
                spec.frame.clone_from(&found.frame);
            }
            spec.base.clone_from(&found.base);
            steps += 1;
            if steps > ctx.windows.len() {
                return error("42P20", format!("window \"{base}\" is defined by itself"));
            }
        }
        let mut partition = vec![];
        for e in &spec.partition_by {
            let typed = self.expr(e, ctx)?;
            check_groupable(&typed.ty)?;
            partition.push(self.sortable(typed)?);
        }
        let mut order = vec![];
        let mut order_type = SqlType::Unknown;
        for (i, item) in spec.order_by.iter().enumerate() {
            let typed = self.expr(&item.expr, ctx)?;
            check_sortable(&typed.ty)?;
            if i == 0 {
                order_type = typed.ty.clone();
            }
            order.push(sort_key(self.sortable(typed)?, item));
        }
        let mut limits = [None, None];
        let frame = match &spec.frame {
            None => Frame_::DEFAULT,
            Some(frame) => {
                if frame.units == FrameUnits::Groups && order.is_empty() {
                    return error("42P20", "GROUPS mode requires an ORDER BY clause");
                }
                let mut bounds = vec![];
                for (side, bound) in [&frame.start, &frame.end].into_iter().enumerate() {
                    let (WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e)) = bound else {
                        bounds.push(match bound {
                            WindowFrameBound::UnboundedPreceding => Bound::UnboundedPreceding,
                            WindowFrameBound::UnboundedFollowing => Bound::UnboundedFollowing,
                            _ => Bound::CurrentRow,
                        });
                        continue;
                    };
                    let is_preceding = matches!(bound, WindowFrameBound::Preceding(_));
                    let offset = self.expr(e, ctx)?;
                    if offset.expr.uses_row() {
                        return error("42P10", format!("argument of {} must not contain variables", symbol_of(frame.units)));
                    }
                    let offset = match frame.units {
                        FrameUnits::Range => {
                            if order.len() != 1 {
                                return error("42P20", "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column");
                            }
                            // Integers have room for the sum.
                            let ty = if order_type.is_integer() { SqlType::Int8 } else { order_type.clone() };
                            let backward = is_preceding != order[0].descending;
                            let key = Typed::new(order[0].expr.clone(), ty.clone());
                            let offset = match offset.ty {
                                SqlType::Unknown if ty.is_date_time() || matches!(ty, SqlType::Time(_)) => {
                                    Typed::new(self.convert(offset, &SqlType::Interval, false)?, SqlType::Interval)
                                }
                                _ => offset,
                            };
                            let limit = self.call(if backward { "-" } else { "+" }, vec![key, offset.clone()]).map_err(|_| {
                                let message = format!(
                                    "RANGE with offset PRECEDING/FOLLOWING is not supported for column type {order_type} and offset type {}",
                                    offset.ty
                                );
                                DovetailError::sql("0A000", message)
                            })?;
                            if limit.ty != ty {
                                let old = std::mem::replace(&mut order[0].expr, Expr::Const(Value::Null));
                                order[0].expr = self.convert(Typed::new(old, ty), &limit.ty, false)?;
                                order_type = limit.ty;
                            }
                            limits[side] = Some(limit.expr);
                            self.settled(offset)?
                        }
                        _ => self.cast(offset, &SqlType::Int8, CastKind::Implicit)?,
                    };
                    bounds.push(if is_preceding { Bound::Preceding(offset) } else { Bound::Following(offset) });
                }
                let end = bounds.pop().unwrap();
                Frame_ { units: frame.units, start: bounds.pop().unwrap(), end, exclude: frame.exclude }
            }
        };
        Ok(Window { partition, order, order_type, frame, limits })
    }
}

use crate::plan::Frame as Frame_;

impl Frame_ {
    const DEFAULT: Frame_ =
        Frame_ { units: FrameUnits::Range, start: Bound::UnboundedPreceding, end: Bound::CurrentRow, exclude: FrameExclude::Nothing };
}

fn symbol_of(units: FrameUnits) -> &'static str {
    match units {
        FrameUnits::Rows => "ROWS",
        FrameUnits::Range => "RANGE",
        FrameUnits::Groups => "GROUPS",
    }
}

impl Place {
    fn name(self) -> &'static str {
        match self {
            Place::Select => "the select list",
            Place::Having => "HAVING",
            Place::Aggregate => "aggregate function calls",
            Place::Window => "window function calls",
            Place::Clause(name) | Place::Limit(name) => name,
        }
    }
}

/// A literal in a row is a text.
fn settled(ty: &SqlType) -> SqlType {
    if *ty == SqlType::Unknown { SqlType::Text } else { ty.clone() }
}

fn record(items: Vec<Typed>) -> Typed {
    let (items, types) = items.into_iter().map(|t| (t.expr, settled(&t.ty))).unzip();
    Typed::new(Expr::Record { items, types }, SqlType::Record)
}
