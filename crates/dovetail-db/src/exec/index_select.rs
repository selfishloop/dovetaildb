//! `SELECT columns FROM table WHERE column = constant` through a secondary index, without the setup that
//! general queries need. Everything else, and every error, is left to the general executor.

use dovetail_common::{DataType, Result, Value};
use dovetail_sql::{BinaryOp, Expr, SelectItem, SelectStmt, TableFactor};
use dovetail_txn::Snapshot;

use super::expr::{bind_expr, eval_bound, is_truthy, BoundExpr, RowLayout};
use super::{
    matches_col, try_extract_pk_eq, try_match_composite_btree_index, try_match_scalar_btree_index,
    ScalarIndexQuery,
};
use crate::json_index::IndexKeys;
use crate::{Database, QueryResult};

impl Database {
    pub(super) fn try_exec_index_select(
        &self,
        sel: &SelectStmt,
        params: &[Value],
        snap: &Snapshot,
    ) -> Result<Option<QueryResult>> {
        let SelectStmt {
            ctes,
            distinct: false,
            distinct_on,
            projection,
            from: Some(TableFactor::Table { name, alias }),
            joins,
            where_clause: Some(filter @ Expr::BinaryOp { left, op: BinaryOp::Eq, right }),
            group_by,
            grouping_sets: None,
            having: None,
            set_op: None,
            order_by,
            limit: None,
            offset: None,
        } = sel
        else {
            return Ok(None);
        };
        if !(ctes.is_empty()
            && distinct_on.is_empty()
            && joins.is_empty()
            && group_by.is_empty()
            && order_by.is_empty())
        {
            return Ok(None);
        }
        // Views and system tables come before tables of the same name.
        let is_system = |prefix: &str| {
            name.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        };
        if name.contains('.')
            || is_system("pg_")
            || is_system("sqlite_")
            || !self.views.read().unwrap().is_empty()
        {
            return Ok(None);
        }
        let Some(tid) = self.table_id(name) else {
            return Ok(None);
        };
        let entry = self.get_table(tid)?;
        if entry.json_indexes.read().unwrap().is_empty() {
            return Ok(None);
        }
        let schema = &entry.schema;
        let alias = alias.as_deref().unwrap_or(name);
        let resolve = |e: &Expr| {
            schema.columns.iter().position(|column| matches_col(e, alias, &column.name))
        };

        // The condition, for a row that consists of the compared column only.
        let (column, constant, column_first) = match (resolve(left), resolve(right)) {
            (Some(column), None) => (column, right, true),
            (None, Some(column)) => (column, left, false),
            _ => return Ok(None),
        };
        if !matches!(**constant, Expr::Literal(_) | Expr::Param(_)) {
            return Ok(None);
        }
        let Ok(constant) = bind_expr(constant, &RowLayout { columns: Vec::new() }, params) else {
            return Ok(None);
        };
        let exact_int = matches!(constant, BoundExpr::Literal(Value::Int64(_)))
            && schema.columns[column].data_type == DataType::Int64;
        let (left, right) = if column_first {
            (BoundExpr::Column(0), constant)
        } else {
            (constant, BoundExpr::Column(0))
        };
        let condition =
            BoundExpr::Binary { left: Box::new(left), op: BinaryOp::Eq, right: Box::new(right) };

        let mut names = Vec::with_capacity(projection.len());
        let mut columns = Vec::with_capacity(projection.len());
        for item in projection {
            match item {
                SelectItem::Wildcard => {
                    names.extend(schema.columns.iter().map(|c| c.name.clone()));
                    columns.extend(0..schema.columns.len());
                }
                SelectItem::Expr { expr: expr @ Expr::Column { name, .. }, alias } => {
                    let Some(column) = resolve(expr) else {
                        return Ok(None);
                    };
                    names.push(alias.as_ref().unwrap_or(name).clone());
                    columns.push(column);
                }
                _ => return Ok(None),
            }
        }

        if try_extract_pk_eq(filter, &entry, alias, params).is_some() {
            return Ok(None);
        }
        enum Lookup {
            Composite(Vec<Value>),
            Scalar(ScalarIndexQuery),
        }
        // In the same order as the general executor.
        let matched = try_match_composite_btree_index(filter, &entry, alias, params)
            .map(|(index, prefix)| (index, Lookup::Composite(prefix)))
            .or_else(|| {
                try_match_scalar_btree_index(filter, &entry, alias, params)
                    .map(|(index, query)| (index, Lookup::Scalar(query)))
            });
        let Some((index, query)) = matched else {
            return Ok(None);
        };
        let Some(index) = entry.json_indexes.read().unwrap().get(&index).cloned() else {
            return Ok(None);
        };
        let lookup = |keys: IndexKeys<'_>| -> Result<Vec<i64>> {
            let mut pks = match &query {
                Lookup::Composite(prefix) => return keys.lookup_composite_prefix(prefix),
                Lookup::Scalar(ScalarIndexQuery::EqStr(s)) => keys.lookup_expr_str(s)?,
                Lookup::Scalar(ScalarIndexQuery::EqI64(n)) => keys.lookup_expr_i64(*n)?,
                Lookup::Scalar(ScalarIndexQuery::EqBool(b)) => keys.lookup_bool(*b)?,
                Lookup::Scalar(ScalarIndexQuery::RangeI64(lo, hi)) => keys.range_scan_i64(*lo, *hi)?,
            };
            pks.sort_unstable();
            Ok(pks)
        };
        let result = |rows| Ok(Some(QueryResult { columns: names, rows, rows_affected: 0 }));

        // The index alone has the answer if it is up to date and no other column is needed.
        if let (true, Lookup::Scalar(ScalarIndexQuery::EqI64(value))) = (exact_int, &query) {
            let pk_column = (!entry.constraints.synthetic_pk).then_some(schema.primary_key_col);
            if columns.iter().all(|c| *c == column || Some(*c) == pk_column) {
                if let Some(settled) = self.settled_indexes(snap) {
                    let pks = lookup(index.current_keys())?;
                    if self.settled_indexes(snap) == Some(settled) {
                        let row = |pk| {
                            let value = |c: &usize| if *c == column { *value } else { pk };
                            columns.iter().map(|c| Value::Int64(value(c))).collect()
                        };
                        return result(pks.into_iter().map(row).collect());
                    }
                }
            }
        }

        let candidates = self.index_candidates(&entry, &index, lookup)?;
        let rows = self.rows_at_snapshot(&entry, &candidates.pks, snap, |_, row| {
            let compared = [row.get_value(column).to_owned()];
            if !is_truthy(&eval_bound(&condition, &compared, &self.json_dict)?) {
                return Ok(None);
            }
            Ok(Some(columns.iter().map(|c| row.get_value(*c).to_owned()).collect()))
        })?;
        result(rows)
    }
}
