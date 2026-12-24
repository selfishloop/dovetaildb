//! Compiled expressions of the catalog: defaults, generated columns, CHECK constraints and the
//! conditions of partial indexes.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use dovetail_common::{DovetailError, Result, SqlType, TableId, TableSchema, Value};
use dovetail_json::JsonKeyDict;
use dovetail_query::analyze::write::{ColumnRule, Target};
use dovetail_query::analyze::Analyzer;
use dovetail_query::cast::Names;
use dovetail_query::eval::{eval_owned, Database, Emit, Env, ScanRequest, Scope};
use dovetail_query::plan::{Expr, Index, IndexKind, Relation, Row, Table, TableColumn};
use dovetail_sql::parse_expr_sql;

use crate::catalog::{Column, ConstraintKind, TableEntry};
use crate::json_index::{JsonIndex, JsonIndexKind};

/// Stands for the database where an expression may not use it.
struct Nothing(Arc<JsonKeyDict>);

fn unavailable<T>() -> Result<T> {
    Err(DovetailError::sql("42P17", "functions in index predicate must be marked IMMUTABLE"))
}

impl Names for Nothing {
    fn dict(&self) -> &JsonKeyDict {
        &self.0
    }

    fn name_of(&self, _: &SqlType, oid: i64) -> String {
        oid.to_string()
    }

    fn oid_of(&self, _: &SqlType, _: &str) -> Result<i64> {
        unavailable()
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

impl Predicate {
    pub fn new(sql: String, schema: &TableSchema, columns: &[Column], dict: &Arc<JsonKeyDict>) -> Result<Predicate> {
        let table = Table {
            name: schema.name.clone(),
            oid: 0,
            columns: plan_columns(schema, columns),
            key: None,
            primary_key: vec![],
            indexes: vec![],
            rows: 0,
            handle: Arc::new(()),
        };
        let ast = parse_expr_sql(&sql)?;
        let nothing = Arc::new(Nothing(dict.clone()));
        let condition = Analyzer::new(&*nothing, vec![]).check(&Arc::new(table), &ast, "index predicate")?;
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
}

impl Rules {
    pub fn new(entry: &TableEntry, table: &Arc<Table>, db: &dyn Database) -> Result<Rules> {
        let mut rules = Rules { columns: vec![], checks: vec![], generated: vec![] };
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

    /// NOT NULL and CHECK.
    pub fn check(&self, entry: &TableEntry, row: &Row, env: &Env) -> Result<()> {
        let table = entry.name();
        for (column, value) in entry.schema.columns.iter().zip(row) {
            if !column.nullable && *value == Value::Null {
                let name = &column.name;
                return Err(DovetailError::sql("23502", format!("null value in column \"{name}\" of relation \"{table}\" violates not-null constraint")));
            }
        }
        for (name, condition) in &self.checks {
            if condition.test(&Scope::new(row, None), env)? == Some(false) {
                return Err(DovetailError::sql("23514", format!("new row for relation \"{table}\" violates check constraint \"{name}\"")));
            }
        }
        Ok(())
    }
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
    let index = |index: &Arc<JsonIndex>| Index {
        name: index.name.clone(),
        kind: match &index.kind {
            JsonIndexKind::ScalarBTree | JsonIndexKind::CompositeBTree { .. } => IndexKind::BTree,
            JsonIndexKind::PathExpression { path_str, .. } => IndexKind::JsonPath(path_str.clone()),
            JsonIndexKind::Gin => IndexKind::Gin,
            JsonIndexKind::Fts => IndexKind::FullText,
        },
        columns: index.columns(),
        unique: index.unique,
        predicate: index.predicate.as_ref().map(|p| p.ast.clone()),
        condition: index.predicate.as_ref().map(Predicate::parts).unwrap_or_default(),
    };
    let table = Arc::new(Table {
        name: entry.name().to_owned(),
        oid: entry.oid(),
        columns: plan_columns(&entry.schema, &entry.columns),
        key: entry.key,
        primary_key: entry.primary_key().map_or(vec![], |(_, columns)| columns.to_vec()),
        indexes: entry.indexes.iter().map(index).collect(),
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

pub(crate) fn target<'t>(entry: &'t TableEntry, table: &'t Arc<Table>, rules: &'t Rules) -> Target<'t> {
    Target { table, rules: &rules.columns, primary_key: entry.primary_key().map(|(c, _)| &c.name[..]) }
}
