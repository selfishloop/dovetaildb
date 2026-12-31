//! Compiled expressions of the catalog: defaults, generated columns, CHECK constraints and the
//! conditions of partial indexes.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use dovetail_common::{DovetailError, Result, SqlType, TableId, TableSchema, Value, Violation};
use dovetail_json::JsonKeyDict;
use dovetail_query::analyze::write::ColumnRule;
use dovetail_query::analyze::Analyzer;
use dovetail_query::cast::{value_text, Names};
use dovetail_query::eval::{eval_owned, Database, Emit, Env, ScanRequest, Scope};
use dovetail_query::fulltext::Config;
use dovetail_query::plan::{Expr, Index, IndexKind, Relation, Row, Table, TableColumn, EXPRESSION};
use dovetail_sql::parse_expr_sql;

use crate::catalog::{quote_name, Column, ConstraintKind, TableEntry, Types};
use crate::json_index::{JsonIndex, JsonIndexKind};
use crate::session::split_name;

/// Stands for the database where an expression may not use it.
pub(crate) struct Nothing {
    dict: Arc<JsonKeyDict>,
    types: Types,
}

impl Nothing {
    pub fn new(dict: &Arc<JsonKeyDict>, types: &Types) -> Nothing {
        Nothing { dict: dict.clone(), types: types.clone() }
    }
}

fn not_immutable<T>(what: &str) -> Result<T> {
    Err(DovetailError::sql("42P17", format!("functions in index {what} must be marked IMMUTABLE")))
}

fn unavailable<T>() -> Result<T> {
    not_immutable("predicate")
}

impl Names for Nothing {
    fn dict(&self) -> &JsonKeyDict {
        &self.dict
    }

    fn name_of(&self, _: &SqlType, oid: i64) -> String {
        oid.to_string()
    }

    fn oid_of(&self, ty: &SqlType, name: &str) -> Result<i64> {
        match ty {
            // They are always the same.
            SqlType::RegConfig => Ok(Config::named(name)?.oid()),
            _ => unavailable(),
        }
    }
}

impl Database for Nothing {
    fn relation(&self, _: &str) -> Result<Option<Relation>> {
        unavailable()
    }

    fn scan(&self, _: &ScanRequest, _: &mut Row, _: &mut dyn FnMut(&Row) -> Result<bool>, _: Emit) -> Result<()> {
        unavailable()
    }

    fn system(&self, _: &str, _: &[Value]) -> Result<Value> {
        unavailable()
    }

    fn type_named(&self, name: &str) -> Result<SqlType> {
        self.types.pinned(name).ok_or_else(|| DovetailError::sql("42704", format!("type \"{name}\" does not exist")))
    }

    fn transaction_time(&self) -> i64 {
        0
    }
}

fn plan_columns(schema: &TableSchema, columns: &[Column]) -> Vec<TableColumn> {
    let pairs = schema.columns.iter().zip(columns);
    pairs.map(|(c, own)| TableColumn { name: c.name.clone(), ty: own.ty.clone(), nullable: c.nullable }).collect()
}

/// The condition of a partial index.
#[derive(Clone)]
pub(crate) struct Predicate {
    pub sql: String,
    pub ast: dovetail_sql::Expr,
    condition: Expr,
    nothing: Arc<Nothing>,
}

fn bare_table(schema: &TableSchema, columns: &[Column]) -> Arc<Table> {
    Arc::new(Table {
        name: schema.name.clone(),
        oid: 0,
        columns: plan_columns(schema, columns),
        expressions: vec![],
        key: None,
        primary_key: vec![],
        indexes: vec![],
        is_materialized: false,
        rows: 0,
        handle: Arc::new(()),
    })
}

/// What an index holds instead of a column.
#[derive(Clone)]
pub(crate) struct KeyExpression {
    pub sql: String,
    pub ast: dovetail_sql::Expr,
    pub ty: SqlType,
    /// Those of the table that it uses.
    pub columns: Vec<usize>,
    value: Expr,
    nothing: Arc<Nothing>,
}

impl KeyExpression {
    pub fn new(sql: String, schema: &TableSchema, columns: &[Column], dict: &Arc<JsonKeyDict>, types: &Types) -> Result<KeyExpression> {
        let ast = parse_expr_sql(&sql)?;
        let nothing = Arc::new(Nothing { dict: dict.clone(), types: types.clone() });
        let typed = Analyzer::new(&*nothing, vec![]).index_expression(&bare_table(schema, columns), &ast)?;
        if !typed.expr.is_pure() {
            return not_immutable("expression");
        }
        let mut used = vec![];
        typed.expr.any(&mut |e, _| {
            used.extend(if let Expr::Column(c) = e { Some(*c) } else { None });
            false
        });
        Ok(KeyExpression { sql, ast, ty: typed.ty, columns: used, value: typed.expr, nothing })
    }

    /// Files of this version may only get those that depend on nothing else.
    pub fn check_immutable(&self) -> Result<()> {
        if self.value.is_immutable() { Ok(()) } else { not_immutable("expression") }
    }

    pub fn value(&self, row: &[Value]) -> Result<Value> {
        eval_owned(&self.value, &Scope::new(row, None), &Env::new(&*self.nothing, &[]))
    }

    /// The name of the column of the index.
    pub fn name(&self) -> &str {
        dovetail_query::analyze::output_name(&self.ast).unwrap_or("expr")
    }
}

impl Predicate {
    pub fn check_immutable(&self) -> Result<()> {
        if self.condition.is_immutable() { Ok(()) } else { unavailable() }
    }

    pub fn new(sql: String, schema: &TableSchema, columns: &[Column], dict: &Arc<JsonKeyDict>, types: &Types) -> Result<Predicate> {
        let ast = parse_expr_sql(&sql)?;
        let nothing = Arc::new(Nothing { dict: dict.clone(), types: types.clone() });
        let condition = Analyzer::new(&*nothing, vec![]).check(&bare_table(schema, columns), &ast, "index predicate")?;
        if !condition.is_pure() {
            return unavailable();
        }
        Ok(Predicate { sql, ast, condition, nothing })
    }

    /// The conditions that must all be true.
    fn parts(&self) -> Vec<Expr> {
        let mut parts = vec![];
        self.condition.clone().split(&mut parts);
        parts
    }

    pub fn holds(&self, row: &[Value]) -> Result<bool> {
        let env = Env::new(&*self.nothing, &[]);
        Ok(self.condition.test(&Scope::new(row, None), &env)? == Some(true))
    }
}

/// What the rows of a table must follow.
pub(crate) struct Rules {
    pub columns: Vec<ColumnRule>,
    /// In the order of their names, as PostgreSQL checks them.
    pub checks: Vec<(String, Expr)>,
    pub generated: Vec<(usize, Expr)>,
    /// If they need nothing from the database.
    pub are_pure: bool,
    /// If they need no setting of the session either.
    pub are_immutable: bool,
}

impl Rules {
    pub fn new(entry: &TableEntry, table: &Arc<Table>, db: &dyn Database) -> Result<Rules> {
        let mut rules = Rules { columns: vec![], checks: vec![], generated: vec![], are_pure: true, are_immutable: true };
        for (i, column) in entry.columns.iter().enumerate() {
            if let Some(sql) = &column.generated {
                rules.generated.push((i, Analyzer::new(db, vec![]).generated_value(table, &parse_expr_sql(sql)?, i)?));
            }
            rules.columns.push(ColumnRule {
                default: column.default.as_deref().map(parse_expr_sql).transpose()?,
                generated: column.generated.is_some(),
                identity_always: column.identity == Some(true),
            });
        }
        for constraint in &entry.constraints {
            if let ConstraintKind::Check(sql) = &constraint.kind {
                let condition = Analyzer::new(db, vec![]).check(table, &parse_expr_sql(sql)?, "check constraint")?;
                rules.checks.push((constraint.name.clone(), condition));
            }
        }
        let all = || rules.checks.iter().map(|(_, e)| e).chain(rules.generated.iter().map(|(_, e)| e));
        (rules.are_pure, rules.are_immutable) = (all().all(Expr::is_pure), all().all(Expr::is_immutable));
        rules.checks.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(rules)
    }

    /// Fills in the generated columns.
    pub fn generate(&self, row: &mut Row, env: &Env) -> Result<()> {
        for (column, value) in &self.generated {
            row[*column] = eval_owned(value, &Scope::new(row, None), env)?;
        }
        Ok(())
    }

    /// If a row stays right when some of its columns get values that are not NULL.
    pub fn allow_numbers(&self) -> bool {
        self.checks.is_empty() && self.generated.is_empty()
    }

    /// NOT NULL and CHECK.
    pub fn check(&self, entry: &TableEntry, row: &Row, env: &Env) -> Result<()> {
        let table = || split_name(entry.name()).1;
        let failing = || format!("Failing row contains {}.", row_text(entry, row, env));
        for (column, value) in entry.schema.columns.iter().zip(row) {
            if !column.nullable && *value == Value::Null {
                let message = format!("null value in column \"{}\" of relation \"{}\" violates not-null constraint", column.name, table());
                let column = column.name.clone();
                return Err(DovetailError::Violation(Box::new(Violation { column, ..violation("23502", message, failing(), entry, "") })));
            }
        }
        for (name, condition) in &self.checks {
            if condition.test(&Scope::new(row, None), env)? == Some(false) {
                let message = format!("new row for relation \"{}\" violates check constraint \"{name}\"", table());
                return Err(DovetailError::Violation(Box::new(violation("23514", message, failing(), entry, name))));
            }
        }
        Ok(())
    }
}

pub(crate) fn violation(code: &'static str, message: String, detail: String, entry: &TableEntry, constraint: &str) -> Violation {
    Violation { code, message, detail, table: entry.name().to_owned(), column: String::new(), constraint: constraint.to_owned() }
}

/// A row for a message, with long values cut.
fn row_text(entry: &TableEntry, row: &[Value], names: &dyn Names) -> String {
    const LONGEST: usize = 64;
    let text = |(value, column): (&Value, &Column)| match value {
        Value::Null => "null".to_owned(),
        value => {
            let text = value_text(value, &column.ty, names);
            if text.len() <= LONGEST {
                return text;
            }
            let end = (0..=LONGEST).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
            format!("{}...", &text[..end])
        }
    };
    format!("({})", row.iter().zip(&entry.columns).map(text).collect::<Vec<_>>().join(", "))
}

/// `Key (a, b)=(1, 2)`, for a message.
pub(crate) fn key_text(entry: &TableEntry, columns: &[usize], values: &[Value], names: &dyn Names) -> String {
    let all: Vec<_> = columns.iter().map(|c| quote_name(&entry.schema.columns[*c].name)).collect();
    let texts = columns.iter().zip(values).map(|(c, v)| match v {
        Value::Null => "null".to_owned(),
        v => value_text(v, &entry.columns[*c].ty, names),
    });
    format!("Key ({})=({})", all.join(", "), texts.collect::<Vec<_>>().join(", "))
}

/// Like [`key_text`] for an index, which may have expressions.
pub(crate) fn index_key_text(entry: &TableEntry, index: &JsonIndex, values: &[Value], names: &dyn Names) -> String {
    let (mut all, mut texts) = (vec![], vec![]);
    for (c, value) in index.columns().into_iter().zip(values) {
        let ty = match (index.expression(c), &index.kind) {
            (Some(e), _) => &e.ty,
            (None, JsonIndexKind::PathExpression { .. }) => &SqlType::Text,
            (None, _) => &entry.columns[c].ty,
        };
        all.push(crate::definitions::with_names(&crate::definitions::index_column(entry, index, c, true), names));
        texts.push(if *value == Value::Null { "null".to_owned() } else { value_text(value, ty, names) });
    }
    format!("Key ({})=({})", all.join(", "), texts.join(", "))
}

/// The number of the storage of a table in a plan. The entry itself comes from the catalog that the
/// statement uses.
pub(crate) fn storage_of(table: &Table) -> TableId {
    table.handle.downcast_ref().copied().unwrap_or(0)
}

/// A table as queries see it. It is made again if the number of rows has become quite another one,
/// because that changes which plan is the best.
pub(crate) fn plan_table(entry: &TableEntry) -> Arc<Table> {
    let rows = entry.state.rows.load(Ordering::Relaxed).max(0) as u64;
    if let Some(table) = &*entry.plan.read().unwrap() {
        if !has_changed(table.rows, rows) {
            return table.clone();
        }
    }
    // Indexes with the same expression share its number.
    let mut expressions: Vec<(Expr, SqlType)> = vec![];
    let mut number = |index: &JsonIndex, c: usize| match index.expression(c) {
        None => c,
        Some(e) => EXPRESSION + expressions.iter().position(|(own, _)| *own == e.value).unwrap_or_else(|| {
            expressions.push((e.value.clone(), e.ty.clone()));
            expressions.len() - 1
        }),
    };
    let index = |index: &Arc<JsonIndex>| Index {
        name: split_name(&index.name).1.to_owned(),
        kind: match &index.kind {
            JsonIndexKind::ScalarBTree | JsonIndexKind::CompositeBTree { .. } => IndexKind::BTree,
            JsonIndexKind::PathExpression { path_str, .. } => IndexKind::JsonPath(path_str.clone()),
            JsonIndexKind::Gin => IndexKind::Gin,
            JsonIndexKind::Fts => IndexKind::FullText,
        },
        columns: index.columns().into_iter().map(|c| number(index, c)).collect(),
        unique: index.unique && !index.is_deferrable,
        is_deferrable: index.is_deferrable,
        predicate: index.predicate.as_ref().map(|p| p.ast.clone()),
        condition: index.predicate.as_ref().map(Predicate::parts).unwrap_or_default(),
    };
    let indexes = entry.indexes.iter().map(index).collect();
    let table = Arc::new(Table {
        name: entry.name().to_owned(),
        oid: entry.oid(),
        columns: plan_columns(&entry.schema, &entry.columns),
        key: entry.key,
        primary_key: entry.primary_key().filter(|(own, _)| !own.flags.deferrable).map_or(vec![], |(_, columns)| columns.to_vec()),
        indexes,
        is_materialized: entry.materialized.is_some(),
        expressions,
        rows,
        handle: Arc::new(entry.table_id()),
    });
    *entry.plan.write().unwrap() = Some(table.clone());
    table
}

/// If a plan for `before` rows may be a bad one for `now` rows.
pub(crate) fn has_changed(before: u64, now: u64) -> bool {
    let (before, now) = (before.max(16), now.max(16));
    now > before * 4 || before > now * 4
}

