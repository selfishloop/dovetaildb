use dovetail_common::{DovetailError, Result, SqlType};

use super::Parser;
use crate::ast::*;
use crate::lexer::Token;

/// The most queries inside each other. The work for them grows with the square of their number, and
/// PostgreSQL ends between 1000 and 3000 too.
const MAX_QUERIES: usize = 1500;

impl Parser {
    /// Whether a query starts here, possibly after opening parentheses.
    pub(super) fn at_query_after_parens(&self) -> bool {
        let mut ahead = 0;
        while self.peek_at(ahead) == &Token::LParen {
            ahead += 1;
        }
        let starts = ["SELECT", "WITH", "VALUES"].iter().any(|kw| self.peek_kw_at(ahead, kw));
        if !starts || ahead < 2 {
            return starts;
        }
        // `((SELECT 1) + 2)` is an expression, `((SELECT 1) UNION SELECT 2)` a query.
        let mut depth = 0;
        let mut at = 0;
        loop {
            match self.peek_at(at) {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::Eof => return true,
                _ => {}
            }
            at += 1;
            if depth == ahead as i32 - 1 && at > ahead {
                break;
            }
        }
        const AFTER: [&str; 7] = ["UNION", "INTERSECT", "EXCEPT", "ORDER", "LIMIT", "OFFSET", "FETCH"];
        self.peek_at(at) == &Token::RParen || AFTER.iter().any(|kw| self.peek_kw_at(at, kw))
    }

    pub(super) fn at_query(&self) -> bool {
        ["SELECT", "WITH", "VALUES"].iter().any(|kw| self.peek_kw(kw))
            || (self.peek() == &Token::LParen && self.at_query_after_parens())
    }

    pub(super) fn parse_ctes(&mut self) -> Result<Vec<CteDef>> {
        let recursive = self.consume_kw("RECURSIVE");
        self.comma_list(|p| {
            let name = p.expect_ident()?;
            let columns = match p.peek() {
                Token::LParen => p.parse_ident_list()?,
                _ => vec![],
            };
            p.expect_kw("AS")?;
            if !p.consume_kws(&["NOT", "MATERIALIZED"]) {
                p.consume_kw("MATERIALIZED");
            }
            p.expect_token(Token::LParen)?;
            let mut change = None;
            let query = p.inside_queries(1, |p| {
                p.nested(|p| {
                    let ctes = if p.consume_kw("WITH") { p.parse_ctes()? } else { vec![] };
                    if p.at_change() {
                        change = Some(p.parse_change(ctes)?);
                        return Ok(SelectStmt::default());
                    }
                    p.parse_select_after(ctes)
                })
            })?;
            p.expect_token(Token::RParen)?;
            if p.peek_kw("SEARCH") || p.peek_kw("CYCLE") {
                return Err(DovetailError::unsupported("SEARCH and CYCLE"));
            }
            Ok(CteDef { name, columns, query, change: change.map(Box::new), recursive })
        })
    }

    pub(super) fn at_change(&self) -> bool {
        ["INSERT", "UPDATE", "DELETE", "MERGE"].iter().any(|kw| self.peek_kw(kw))
    }

    /// Must follow [`Self::at_change`].
    pub(super) fn parse_change(&mut self, ctes: Vec<CteDef>) -> Result<Statement> {
        Ok(if self.consume_kw("INSERT") {
            Statement::Insert(self.parse_insert(ctes)?)
        } else if self.consume_kw("UPDATE") {
            Statement::Update(self.parse_update(ctes)?)
        } else if self.consume_kw("DELETE") {
            Statement::Delete(self.parse_delete(ctes)?)
        } else {
            self.expect_kw("MERGE")?;
            Statement::Merge(Box::new(self.parse_merge(ctes)?))
        })
    }

    pub(super) fn parse_select(&mut self) -> Result<SelectStmt> {
        self.inside_queries(1, Self::parse_whole_select)
    }

    /// `f` reads something that becomes `n` queries inside each other.
    pub(super) fn inside_queries<T>(&mut self, n: usize, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.queries + n > MAX_QUERIES {
            return Err(DovetailError::sql("54001", "stack depth limit exceeded"));
        }
        self.queries += n;
        let result = f(self);
        self.queries -= n;
        result
    }

    fn parse_whole_select(&mut self) -> Result<SelectStmt> {
        self.nested(|p| {
            let ctes = match p.consume_kw("WITH") {
                true => p.parse_ctes()?,
                false => vec![],
            };
            p.parse_select_after(ctes)
        })
    }

    /// The query behind its `WITH` clause.
    fn parse_select_after(&mut self, ctes: Vec<CteDef>) -> Result<SelectStmt> {
        let mut stmt = self.parse_set_operations(false)?;
        // `(SELECT .. LIMIT 5) LIMIT 2` has two limits, so the inner query becomes a table.
        let more = ["ORDER", "LIMIT", "OFFSET", "FETCH", "FOR"].iter().any(|kw| self.peek_kw(kw));
        if more && stmt.is_finished() {
            stmt = as_table(stmt);
        }
        stmt.ctes.splice(0..0, ctes);
        self.parse_query_tail(&mut stmt)?;
        Ok(stmt)
    }

    /// `ORDER BY`, `LIMIT`, `OFFSET`, `FETCH` and `FOR UPDATE`
    fn parse_query_tail(&mut self, stmt: &mut SelectStmt) -> Result<()> {
        if self.consume_kw("ORDER") {
            self.expect_kw("BY")?;
            stmt.order_by = self.parse_order_by_list()?;
        }
        loop {
            if self.consume_kw("LIMIT") {
                stmt.limit = if self.consume_kw("ALL") { None } else { Some(self.parse_expr()?) };
            } else if self.consume_kw("OFFSET") {
                stmt.offset = Some(self.parse_expr()?);
                let _ = self.consume_kw("ROWS") || self.consume_kw("ROW");
            } else if self.consume_kw("FETCH") {
                if !self.consume_kw("FIRST") {
                    self.expect_kw("NEXT")?;
                }
                let one = self.peek_kw("ROW") || self.peek_kw("ROWS");
                stmt.limit = Some(if one { Expr::Literal(Literal::Int(1)) } else { self.parse_expr()? });
                if !self.consume_kw("ROWS") {
                    self.expect_kw("ROW")?;
                }
                if self.consume_kws(&["WITH", "TIES"]) {
                    stmt.with_ties = true;
                } else {
                    self.expect_kw("ONLY")?;
                }
            } else if self.consume_kw("FOR") {
                let lock = if self.consume_kw("UPDATE") {
                    RowLock::Update
                } else if self.consume_kws(&["NO", "KEY", "UPDATE"]) {
                    RowLock::NoKeyUpdate
                } else if self.consume_kw("SHARE") {
                    RowLock::Share
                } else if self.consume_kws(&["KEY", "SHARE"]) {
                    RowLock::KeyShare
                } else {
                    return Err(self.unexpected());
                };
                let of = if self.consume_kw("OF") { self.comma_list(|p| p.expect_ident())? } else { vec![] };
                let wait = if self.consume_kw("NOWAIT") {
                    LockWait::NoWait
                } else if self.consume_kws(&["SKIP", "LOCKED"]) {
                    LockWait::SkipLocked
                } else {
                    LockWait::Block
                };
                stmt.locks.push(LockClause { lock, of, wait });
            } else {
                break;
            }
        }
        Ok(())
    }

    /// A chain of `UNION`, `INTERSECT` and `EXCEPT`. `INTERSECT` binds tighter; with `tight`, only it is parsed.
    fn parse_set_operations(&mut self, tight: bool) -> Result<SelectStmt> {
        let mut stmt = match tight {
            true => self.parse_query_term()?,
            false => self.parse_set_operations(true)?,
        };
        loop {
            let op = if tight && self.consume_kw("INTERSECT") {
                SetOpKind::Intersect
            } else if !tight && self.consume_kw("UNION") {
                SetOpKind::Union
            } else if !tight && self.consume_kw("EXCEPT") {
                SetOpKind::Except
            } else {
                return Ok(stmt);
            };
            let all = self.consume_kw("ALL");
            if !all {
                self.consume_kw("DISTINCT");
            }
            let had_into = self.into.is_some();
            let right = Box::new(match tight {
                true => self.parse_query_term()?,
                false => self.parse_set_operations(true)?,
            });
            if !had_into {
                self.no_into()?;
            }
            if stmt.is_finished() {
                stmt = as_table(stmt);
            }
            self.link()?;
            stmt.set_ops.push(SetOperation { op, all, right });
        }
    }

    fn parse_query_term(&mut self) -> Result<SelectStmt> {
        if self.consume_token(&Token::LParen) {
            let stmt = self.parse_select()?;
            self.expect_token(Token::RParen)?;
            return Ok(stmt);
        }
        if self.consume_kw("VALUES") {
            let values = self.parse_value_rows()?;
            return Ok(SelectStmt { values, ..SelectStmt::default() });
        }
        if self.consume_kw("TABLE") {
            let at = At(self.position());
            let name = self.parse_qualified_name()?;
            let from = Some(TableFactor::Table { name, alias: TableAlias::default(), at });
            return Ok(SelectStmt { projection: vec![SelectItem::Wildcard(At(at.0 - 1))], from, ..SelectStmt::default() });
        }
        self.expect_kw("SELECT")?;
        let mut stmt = SelectStmt::default();
        if self.consume_kw("DISTINCT") {
            if self.consume_kw("ON") {
                self.expect_token(Token::LParen)?;
                stmt.distinct_on = self.parse_expr_list()?;
                self.expect_token(Token::RParen)?;
            } else {
                stmt.distinct = true;
            }
        } else {
            self.consume_kw("ALL");
        }
        // PostgreSQL allows a SELECT without columns, `EXISTS (SELECT FROM t)`.
        let empty = matches!(self.peek(), Token::Eof | Token::RParen | Token::Semicolon)
            || ["FROM", "WHERE", "UNION", "EXCEPT", "INTERSECT"].iter().any(|kw| self.peek_kw(kw));
        if !empty {
            stmt.projection = self.parse_select_items()?;
        }
        if self.consume_kw("INTO") {
            if self.queries != 1 || self.into.is_some() {
                return Err(DovetailError::syntax("SELECT ... INTO is not allowed here"));
            }
            let temporary = self.consume_kw("TEMP") || self.consume_kw("TEMPORARY");
            if !temporary {
                self.consume_kw("UNLOGGED");
            }
            self.consume_kw("TABLE");
            self.into = Some((self.parse_qualified_name()?, temporary));
        }
        if self.consume_kw("FROM") {
            stmt.from = Some(self.parse_table_factor()?);
            stmt.joins = self.parse_joins(true)?;
        }
        if self.consume_kw("WHERE") {
            stmt.where_clause = Some(self.parse_expr()?);
        }
        if self.consume_kw("GROUP") {
            self.expect_kw("BY")?;
            self.parse_group_by(&mut stmt)?;
        }
        if self.consume_kw("HAVING") {
            stmt.having = Some(self.parse_expr()?);
        }
        if self.consume_kw("WINDOW") {
            stmt.windows = self.comma_list(|p| {
                let name = p.expect_ident()?;
                p.expect_kw("AS")?;
                Ok((name, p.parse_window_spec()?))
            })?;
        }
        Ok(stmt)
    }

    /// `(a, b), (c, d)`
    pub(super) fn parse_value_rows(&mut self) -> Result<Vec<Vec<Expr>>> {
        let rows = self.comma_list(|p| {
            p.expect_token(Token::LParen)?;
            let row = p.parse_expr_list()?;
            p.expect_token(Token::RParen)?;
            Ok(row)
        })?;
        if rows.iter().any(|r| r.len() != rows[0].len()) {
            return Err(DovetailError::syntax("VALUES lists must all be the same length"));
        }
        Ok(rows)
    }

    pub(super) fn parse_select_items(&mut self) -> Result<Vec<SelectItem>> {
        self.comma_list(|p| {
            let at = At(p.position());
            if p.consume_token(&Token::Op("*")) {
                return Ok(SelectItem::Wildcard(at));
            }
            if matches!(p.peek(), Token::Ident(_) | Token::Quoted(_)) && p.peek_at(1) == &Token::Dot {
                let mut end = 2;
                while p.peek_at(end + 1) == &Token::Dot {
                    end += 2;
                }
                if p.peek_at(end) == &Token::Op("*") {
                    let mut table = p.parse_label()?;
                    while p.consume_token(&Token::Dot) && p.peek() != &Token::Op("*") {
                        table = p.parse_label()?;
                    }
                    p.advance();
                    return Ok(SelectItem::QualifiedWildcard(table, at));
                }
            }
            let expr = p.parse_expr()?;
            Ok(SelectItem::Expr { expr, alias: p.parse_alias()? })
        })
    }

    /// The joins after a table. `comma` allows `a, b`, whose tables are joined last.
    pub(super) fn parse_joins(&mut self, comma: bool) -> Result<Vec<JoinClause>> {
        let mut joins = vec![];
        loop {
            if comma && self.consume_token(&Token::Comma) {
                let mut right = self.parse_table_factor()?;
                // `a, b JOIN c` joins b with c first, so `c` cannot refer to `a`.
                let inner = self.parse_joins(false)?;
                if !inner.is_empty() {
                    right = TableFactor::Nested { from: Box::new(right), joins: inner, alias: TableAlias::default() };
                }
                self.link()?;
                joins.push(JoinClause { join_type: JoinType::Cross, natural: false, right, on: None, using_cols: vec![] });
                continue;
            }
            let natural = self.consume_kw("NATURAL");
            let join_type = if self.consume_kw("INNER") {
                JoinType::Inner
            } else if self.consume_kw("LEFT") {
                JoinType::Left
            } else if self.consume_kw("RIGHT") {
                JoinType::Right
            } else if self.consume_kw("FULL") {
                JoinType::Full
            } else if !natural && self.consume_kw("CROSS") {
                JoinType::Cross
            } else if natural || self.peek_kw("JOIN") {
                JoinType::Inner
            } else {
                return Ok(joins);
            };
            if matches!(join_type, JoinType::Left | JoinType::Right | JoinType::Full) {
                self.consume_kw("OUTER");
            }
            self.expect_kw("JOIN")?;
            let right = self.parse_table_factor()?;
            let mut join = JoinClause { join_type, natural, right, on: None, using_cols: vec![] };
            if !natural && join_type != JoinType::Cross {
                if self.consume_kw("USING") {
                    join.using_cols = self.parse_ident_list()?;
                } else {
                    // `a JOIN b JOIN c ON .. ON ..` joins b with c first.
                    if !self.peek_kw("ON") {
                        let inner = self.nested_joins(|p| p.parse_joins(false))?;
                        if inner.is_empty() {
                            return Err(self.unexpected());
                        }
                        let from = Box::new(join.right);
                        join.right = TableFactor::Nested { from, joins: inner, alias: TableAlias::default() };
                    }
                    self.expect_kw("ON")?;
                    join.on = Some(self.parse_expr()?);
                }
            }
            self.link()?;
            joins.push(join);
        }
    }

    /// For joins inside of a join, which are as much work as queries inside of each other. They are kept in
    /// larger parts than expressions, so fewer of them fit on a stack.
    fn nested_joins<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.inside_queries(2, |p| p.nested(f))
    }

    /// `[AS] name [(column, ..)]`, and types for the columns of a function.
    pub(super) fn parse_table_alias(&mut self, types: Option<&mut Vec<SqlType>>) -> Result<TableAlias> {
        if let (Some(types), true) = (types, self.peek_kw("AS") || matches!(self.peek(), Token::Ident(_) | Token::Quoted(_))) {
            // `AS alias(column type, ..)` or `AS (column type, ..)`
            let start = self.position();
            self.consume_kw("AS");
            let name = match self.peek() {
                Token::LParen => None,
                _ => self.parse_alias()?,
            };
            if self.consume_token(&Token::LParen) {
                let mut columns = vec![];
                loop {
                    columns.push(self.expect_ident()?);
                    if !matches!(self.peek(), Token::Comma | Token::RParen) {
                        types.push(self.parse_type()?);
                    }
                    if !self.consume_token(&Token::Comma) {
                        break;
                    }
                }
                self.expect_token(Token::RParen)?;
                return Ok(TableAlias { name, columns });
            }
            self.rewind(start);
        }
        let name = self.parse_alias()?;
        let columns = match self.peek() {
            Token::LParen if name.is_some() => self.parse_ident_list()?,
            _ => vec![],
        };
        Ok(TableAlias { name, columns })
    }

    pub(super) fn parse_table_factor(&mut self) -> Result<TableFactor> {
        let lateral = self.consume_kw("LATERAL");
        if self.peek() == &Token::LParen {
            if self.at_query_after_parens() {
                self.advance();
                let query = Box::new(self.parse_select()?);
                self.expect_token(Token::RParen)?;
                return Ok(TableFactor::Subquery { query, alias: self.parse_table_alias(None)?, lateral });
            }
            self.advance();
            let (from, joins) = self.nested_joins(|p| Ok((Box::new(p.parse_table_factor()?), p.parse_joins(false)?)))?;
            self.expect_token(Token::RParen)?;
            return Ok(TableFactor::Nested { from, joins, alias: self.parse_table_alias(None)? });
        }
        if self.peek_kw("JSON_TABLE") && self.peek_at(1) == &Token::LParen {
            return self.parse_json_table();
        }
        let calls = if self.consume_kws(&["ROWS", "FROM"]) {
            self.expect_token(Token::LParen)?;
            let calls = self.comma_list(|p| {
                let name = p.parse_function_name()?;
                let args = p.parse_table_function_args(&name)?;
                Ok((name, args))
            })?;
            self.expect_token(Token::RParen)?;
            calls
        } else {
            self.consume_kw("ONLY");
            let start = self.position();
            // `CURRENT_DATE` and the like can be used as a table too, but nobody does.
            let name = self.parse_qualified_name()?;
            if self.peek() != &Token::LParen {
                if self.consume_token(&Token::Op("*")) && self.peek_kw("TABLESAMPLE") {
                    return Err(self.unexpected());
                }
                let alias = self.parse_table_alias(None)?;
                if self.peek_kw("TABLESAMPLE") {
                    return Err(DovetailError::unsupported("TABLESAMPLE"));
                }
                return Ok(TableFactor::Table { name, alias, at: At(start) });
            }
            self.rewind(start);
            let name = self.parse_function_name()?;
            let args = self.parse_table_function_args(&name)?;
            vec![(name, args)]
        };
        let ordinality = self.consume_kws(&["WITH", "ORDINALITY"]);
        let mut column_types = vec![];
        let alias = self.parse_table_alias(Some(&mut column_types))?;
        if !column_types.is_empty() && column_types.len() != alias.columns.len() {
            return Err(self.unexpected());
        }
        Ok(TableFactor::Functions { calls, ordinality, alias, column_types })
    }

    fn parse_function_name(&mut self) -> Result<String> {
        let mut name = self.parse_label()?;
        while self.consume_token(&Token::Dot) {
            name = self.parse_label()?;
        }
        Ok(name.to_ascii_lowercase())
    }

    fn parse_table_function_args(&mut self, function: &str) -> Result<Vec<Expr>> {
        self.expect_token(Token::LParen)?;
        let args = match self.peek() {
            Token::RParen => vec![],
            _ => self.comma_list(Self::parse_argument)?,
        };
        self.expect_token(Token::RParen)?;
        super::parameters::arrange(function, args)
    }

    fn parse_group_by(&mut self, stmt: &mut SelectStmt) -> Result<()> {
        let distinct = self.consume_kw("DISTINCT");
        let mut extended = false;
        // Every item gives a list of sets, and the sets of the query are all their combinations.
        let mut sets: Vec<Vec<Expr>> = vec![vec![]];
        for item in self.comma_list(|p| p.parse_grouping_item(&mut extended))? {
            if sets.len() * item.len() > 4096 {
                return Err(DovetailError::sql("54001", "too many grouping sets present (maximum 4096)"));
            }
            sets = sets.iter().flat_map(|set| item.iter().map(move |more| [&set[..], &more[..]].concat())).collect();
        }
        if distinct {
            let mut unique: Vec<Vec<Expr>> = vec![];
            for set in sets {
                if !unique.contains(&set) {
                    unique.push(set);
                }
            }
            sets = unique;
        }
        for expr in sets.iter().flatten() {
            if !stmt.group_by.contains(expr) {
                stmt.group_by.push(expr.clone());
            }
        }
        // `GROUP BY ()` is one group of all rows.
        if extended || stmt.group_by.is_empty() {
            stmt.grouping_sets = Some(sets);
        }
        Ok(())
    }

    fn parse_grouping_item(&mut self, extended: &mut bool) -> Result<Vec<Vec<Expr>>> {
        let rollup = self.peek_kw("ROLLUP");
        if (rollup || self.peek_kw("CUBE")) && self.peek_at(1) == &Token::LParen {
            *extended = true;
            self.advance();
            self.advance();
            // `ROLLUP ((a, b), c)` has two elements.
            let items = self.comma_list(|p| p.parse_grouping_set())?;
            self.expect_token(Token::RParen)?;
            if rollup {
                return Ok((0..=items.len()).rev().map(|n| items[..n].concat()).collect());
            }
            if items.len() > 12 {
                return Err(DovetailError::sql("54011", "CUBE is limited to 12 elements"));
            }
            let chosen = |mask: usize| {
                let picked = items.iter().rev().enumerate().filter(|(bit, _)| mask >> bit & 1 == 1);
                let mut picked: Vec<_> = picked.map(|(_, item)| item.clone()).collect();
                picked.reverse();
                picked.concat()
            };
            return Ok((0..1usize << items.len()).rev().map(chosen).collect());
        }
        if self.consume_kws(&["GROUPING", "SETS"]) {
            *extended = true;
            self.expect_token(Token::LParen)?;
            let sets = self.comma_list(|p| p.nested(|p| p.parse_grouping_item(&mut true)))?;
            self.expect_token(Token::RParen)?;
            return Ok(sets.concat());
        }
        Ok(vec![self.parse_grouping_set()?])
    }

    /// `a`, `(a, b)` or `()`
    fn parse_grouping_set(&mut self) -> Result<Vec<Expr>> {
        if self.peek() == &Token::LParen && self.peek_at(1) == &Token::RParen {
            self.advance();
            self.advance();
            return Ok(vec![]);
        }
        Ok(match self.parse_expr()? {
            Expr::Row(items) => items,
            expr => vec![expr],
        })
    }

    pub(super) fn parse_order_by_list(&mut self) -> Result<Vec<OrderByExpr>> {
        self.comma_list(|p| {
            let expr = p.parse_expr()?;
            let mut desc = p.consume_kw("DESC");
            if !desc && !p.consume_kw("ASC") && p.consume_kw("USING") {
                desc = match p.advance() {
                    Token::Op(">") => true,
                    Token::Op("<") => false,
                    _ => return Err(p.unexpected_before()),
                };
            }
            let nulls_first = if p.consume_kws(&["NULLS", "FIRST"]) {
                Some(true)
            } else if p.consume_kws(&["NULLS", "LAST"]) {
                Some(false)
            } else {
                None
            };
            Ok(OrderByExpr { expr, desc, nulls_first })
        })
    }

    fn parse_returning(&mut self) -> Result<Option<Vec<SelectItem>>> {
        match self.consume_kw("RETURNING") {
            true => self.parse_select_items().map(Some),
            false => Ok(None),
        }
    }

    fn parse_where(&mut self) -> Result<Option<Expr>> {
        if self.peek_kw("WHERE") && self.peek_kw_at(1, "CURRENT") && self.peek_kw_at(2, "OF") {
            return Err(DovetailError::unsupported("WHERE CURRENT OF"));
        }
        match self.consume_kw("WHERE") {
            true => self.parse_expr().map(Some),
            false => Ok(None),
        }
    }

    fn parse_assignments(&mut self) -> Result<Vec<Assignment>> {
        self.comma_list(|p| {
            if p.peek() == &Token::LParen {
                let columns = p.parse_ident_list()?;
                p.expect_token(Token::Op("="))?;
                return Ok(Assignment { columns, value: p.parse_expr()? });
            }
            let columns = vec![p.expect_ident()?];
            if p.peek() == &Token::Dot {
                // Nor do columns have fields.
                return Err(DovetailError::sql("42703", format!("column \"{}\" does not exist", columns[0])));
            }
            if p.peek() == &Token::LBracket {
                return Err(DovetailError::unsupported("an assignment to a part of a column"));
            }
            p.expect_token(Token::Op("="))?;
            Ok(Assignment { columns, value: p.parse_expr()? })
        })
    }

    pub(super) fn parse_insert(&mut self, ctes: Vec<CteDef>) -> Result<InsertStmt> {
        let mut or_ignore = false;
        let mut or_replace = false;
        if self.consume_kw("OR") {
            or_ignore = self.consume_kw("IGNORE");
            or_replace = !or_ignore;
            if or_replace {
                self.expect_kw("REPLACE")?;
            }
        }
        self.expect_kw("INTO")?;
        let table_name = self.parse_qualified_name()?;
        let alias = match self.consume_kw("AS") {
            true => Some(self.expect_ident()?),
            false => None,
        };
        let columns = match self.peek() {
            Token::LParen if !self.at_query_after_parens() => Some(self.parse_ident_list()?),
            _ => None,
        };
        let overriding = self.parse_overriding()?;
        let source = if self.consume_kws(&["DEFAULT", "VALUES"]) {
            InsertSource::DefaultValues
        } else if self.peek_kw("VALUES") {
            let start = self.position();
            self.advance();
            let rows = self.parse_value_rows()?;
            let ends = ["UNION", "EXCEPT", "INTERSECT", "ORDER", "LIMIT", "OFFSET"];
            if ends.iter().any(|kw| self.peek_kw(kw)) {
                self.rewind(start);
                InsertSource::Query(Box::new(self.parse_select()?))
            } else {
                InsertSource::Values(rows)
            }
        } else {
            InsertSource::Query(Box::new(self.parse_select()?))
        };
        let mut on_conflict = or_ignore.then(|| OnConflictClause {
            target_columns: vec![],
            target_expressions: vec![],
            target_where: None,
            target_constraint: None,
            action: OnConflictAction::DoNothing,
        });
        if self.consume_kw("ON") {
            self.expect_kw("CONFLICT")?;
            on_conflict = Some(self.parse_on_conflict()?);
        }
        let returning = self.parse_returning()?;
        Ok(InsertStmt { ctes, table_name, alias, columns, source, or_replace, overriding, on_conflict, returning })
    }

    fn parse_overriding(&mut self) -> Result<bool> {
        if !self.consume_kw("OVERRIDING") {
            return Ok(false);
        }
        if !self.consume_kw("SYSTEM") {
            return Err(DovetailError::unsupported("OVERRIDING USER VALUE"));
        }
        self.expect_kw("VALUE")?;
        Ok(true)
    }

    pub(super) fn parse_merge(&mut self, ctes: Vec<CteDef>) -> Result<MergeStmt> {
        self.expect_kw("INTO")?;
        self.consume_kw("ONLY");
        let table_name = self.parse_qualified_name()?;
        let alias = self.parse_alias()?;
        self.expect_kw("USING")?;
        let mut source = self.parse_table_factor()?;
        let joins = self.parse_joins(false)?;
        if !joins.is_empty() {
            source = TableFactor::Nested { from: Box::new(source), joins, alias: TableAlias::default() };
        }
        self.expect_kw("ON")?;
        let on = self.parse_expr()?;
        let mut clauses = vec![];
        while self.consume_kw("WHEN") {
            let is_not = self.consume_kw("NOT");
            self.expect_kw("MATCHED")?;
            let when = if !is_not {
                MergeWhen::Matched
            } else if self.consume_kws(&["BY", "SOURCE"]) {
                MergeWhen::NotMatchedBySource
            } else {
                self.consume_kws(&["BY", "TARGET"]);
                MergeWhen::NotMatchedByTarget
            };
            let condition = if self.consume_kw("AND") { Some(self.parse_expr()?) } else { None };
            self.expect_kw("THEN")?;
            let inserts = when == MergeWhen::NotMatchedByTarget;
            let action = if self.consume_kws(&["DO", "NOTHING"]) {
                MergeAction::Nothing
            } else if inserts {
                self.expect_kw("INSERT")?;
                let columns = if self.peek() == &Token::LParen { Some(self.parse_ident_list()?) } else { None };
                let overriding = self.parse_overriding()?;
                let values = if self.consume_kws(&["DEFAULT", "VALUES"]) {
                    None
                } else {
                    self.expect_kw("VALUES")?;
                    let mut rows = self.parse_value_rows()?;
                    if rows.len() != 1 {
                        return Err(self.unexpected());
                    }
                    rows.pop()
                };
                MergeAction::Insert { columns, overriding, values }
            } else if self.consume_kw("DELETE") {
                MergeAction::Delete
            } else {
                self.expect_kw("UPDATE")?;
                self.expect_kw("SET")?;
                MergeAction::Update(self.parse_assignments()?)
            };
            clauses.push(MergeClause { when, condition, action });
        }
        if clauses.is_empty() {
            return Err(self.unexpected());
        }
        let returning = self.parse_returning()?;
        Ok(MergeStmt { ctes, table_name, alias, source, on, clauses, returning })
    }

    fn parse_on_conflict(&mut self) -> Result<OnConflictClause> {
        let (mut target_columns, mut target_expressions, mut target_where, mut target_constraint) = (vec![], vec![], None, None);
        if self.peek() == &Token::LParen {
            self.advance();
            let items = self.comma_list(|p| {
                let expr = p.parse_expr()?;
                if matches!(p.peek(), Token::Ident(s) if s.to_ascii_lowercase().ends_with("_ops")) {
                    p.advance();
                }
                Ok(expr)
            })?;
            self.expect_token(Token::RParen)?;
            for item in items {
                match item {
                    Expr::Column { name, .. } => target_columns.push(name),
                    other => target_expressions.push(other),
                }
            }
            target_where = self.parse_where()?;
        } else if self.consume_kws(&["ON", "CONSTRAINT"]) {
            target_constraint = Some(self.expect_ident()?);
        }
        self.expect_kw("DO")?;
        let action = if self.consume_kw("NOTHING") {
            OnConflictAction::DoNothing
        } else {
            self.expect_kw("UPDATE")?;
            self.expect_kw("SET")?;
            if target_columns.is_empty() && target_expressions.is_empty() && target_constraint.is_none() {
                return Err(DovetailError::syntax(
                    "ON CONFLICT DO UPDATE requires inference specification or constraint name",
                ));
            }
            OnConflictAction::DoUpdate { assignments: self.parse_assignments()?, where_clause: self.parse_where()? }
        };
        Ok(OnConflictClause { target_columns, target_expressions, target_where, target_constraint, action })
    }

    pub(super) fn parse_update(&mut self, ctes: Vec<CteDef>) -> Result<UpdateStmt> {
        self.consume_kw("ONLY");
        let table_name = self.parse_qualified_name()?;
        let alias = self.parse_alias()?;
        self.expect_kw("SET")?;
        let assignments = self.parse_assignments()?;
        let (mut from, mut joins) = (None, vec![]);
        if self.consume_kw("FROM") {
            from = Some(self.parse_table_factor()?);
            joins = self.parse_joins(true)?;
        }
        let where_clause = self.parse_where()?;
        let returning = self.parse_returning()?;
        Ok(UpdateStmt { ctes, table_name, alias, assignments, from, joins, where_clause, returning })
    }

    pub(super) fn parse_delete(&mut self, ctes: Vec<CteDef>) -> Result<DeleteStmt> {
        self.expect_kw("FROM")?;
        self.consume_kw("ONLY");
        let table_name = self.parse_qualified_name()?;
        let alias = self.parse_alias()?;
        let (mut using, mut joins) = (None, vec![]);
        if self.consume_kw("USING") {
            using = Some(self.parse_table_factor()?);
            joins = self.parse_joins(true)?;
        }
        let where_clause = self.parse_where()?;
        let returning = self.parse_returning()?;
        Ok(DeleteStmt { ctes, table_name, alias, using, joins, where_clause, returning })
    }
}

/// `SELECT * FROM (inner)`
fn as_table(inner: SelectStmt) -> SelectStmt {
    let from = TableFactor::Subquery { query: Box::new(inner), alias: TableAlias::default(), lateral: false };
    SelectStmt { projection: vec![SelectItem::Wildcard(At::NOWHERE)], from: Some(from), ..SelectStmt::default() }
}

impl SelectStmt {
    /// Whether the query already has parts that are applied last, so that nothing can be added to it.
    fn is_finished(&self) -> bool {
        !self.order_by.is_empty() || self.limit.is_some() || self.offset.is_some() || !self.ctes.is_empty()
    }
}
