use dovetail_common::{DataType, DovetailError, Result};

use crate::ast::*;
use crate::lexer::{tokenize, Token};

pub fn parse_sql(sql: &str) -> Result<Statement> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser { tokens, pos: 0 };
    let stmt = parser.parse_statement()?;
    while parser.peek() == &Token::Semicolon {
        parser.advance();
    }
    if parser.peek() != &Token::Eof {
        return Err(DovetailError::InvalidArgument(format!(
            "Unexpected trailing token {:?}",
            parser.peek()
        )));
    }
    Ok(stmt)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    #[inline]
    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    #[inline]
    fn peek_next(&self) -> &Token {
        self.tokens.get(self.pos + 1).unwrap_or(&Token::Eof)
    }

    #[inline]
    fn advance(&mut self) -> Token {
        let t = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn peek_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn consume_kw(&mut self, kw: &str) -> bool {
        if self.peek_kw(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.consume_kw(kw) {
            Ok(())
        } else {
            Err(DovetailError::InvalidArgument(format!(
                "Expected keyword '{}', got {:?}",
                kw,
                self.peek()
            )))
        }
    }

    fn expect_token(&mut self, expected: Token) -> Result<()> {
        if self.peek() == &expected {
            self.advance();
            Ok(())
        } else {
            Err(DovetailError::InvalidArgument(format!(
                "Expected {:?}, got {:?}",
                expected,
                self.peek()
            )))
        }
    }

    fn expect_ident(&mut self) -> Result<String> {
        match self.advance() {
            Token::Ident(s) => Ok(s),
            other => Err(DovetailError::InvalidArgument(format!(
                "Expected identifier, got {:?}",
                other
            ))),
        }
    }

    fn parse_statement(&mut self) -> Result<Statement> {
        if self.consume_kw("EXPLAIN") {
            let inner = self.parse_statement()?;
            return Ok(Statement::Explain(Box::new(inner)));
        }
        if self.consume_kw("BEGIN") {
            let _ = self.consume_kw("TRANSACTION") || self.consume_kw("IMMEDIATE");
            return Ok(Statement::Begin);
        }
        if self.consume_kw("COMMIT") {
            let _ = self.consume_kw("TRANSACTION");
            return Ok(Statement::Commit);
        }
        if self.consume_kw("ROLLBACK") {
            let _ = self.consume_kw("TRANSACTION");
            return Ok(Statement::Rollback);
        }
        if self.consume_kw("CHECKPOINT") {
            return Ok(Statement::Checkpoint);
        }
        if self.consume_kw("VACUUM") {
            return Ok(Statement::Vacuum);
        }
        if self.consume_kw("ANALYZE") {
            let table_name = if matches!(self.peek(), Token::Ident(_)) {
                Some(self.expect_ident()?)
            } else {
                None
            };
            return Ok(Statement::Analyze { table_name });
        }
        if self.peek_kw("SELECT") || self.peek_kw("WITH") {
            return self.parse_select().map(Statement::Select);
        }
        if self.consume_kw("CREATE") {
            if self.consume_kw("TABLE") {
                return self.parse_create_table();
            }
            if self.consume_kw("INDEX") {
                return self.parse_create_index();
            }
            return Err(DovetailError::InvalidArgument(
                "Expected TABLE or INDEX after CREATE".into(),
            ));
        }
        if self.consume_kw("ALTER") {
            return self.parse_alter_table();
        }
        if self.consume_kw("DROP") {
            self.expect_kw("TABLE")?;
            let if_exists = if self.consume_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.expect_ident()?;
            return Ok(Statement::DropTable { name, if_exists });
        }
        if self.consume_kw("INSERT") {
            return self.parse_insert();
        }
        if self.consume_kw("UPDATE") {
            return self.parse_update();
        }
        if self.consume_kw("DELETE") {
            return self.parse_delete();
        }

        Err(DovetailError::InvalidArgument(format!(
            "Unsupported SQL statement starting with {:?}",
            self.peek()
        )))
    }

    fn parse_data_type(&mut self) -> Result<(DataType, bool)> {
        let raw = self.expect_ident()?;
        if self.peek() == &Token::LParen {
            self.advance();
            while self.peek() != &Token::RParen && self.peek() != &Token::Eof {
                self.advance();
            }
            self.expect_token(Token::RParen)?;
        }
        match raw.to_ascii_uppercase().as_str() {
            "SERIAL" | "BIGSERIAL" => Ok((DataType::Int64, true)),
            "INT" | "INTEGER" | "BIGINT" | "INT64" | "SMALLINT" => Ok((DataType::Int64, false)),
            "FLOAT" | "DOUBLE" | "REAL" | "NUMERIC" | "DECIMAL" => {
                let _ = self.consume_kw("PRECISION");
                Ok((DataType::Float64, false))
            }
            "BOOL" | "BOOLEAN" => Ok((DataType::Bool, false)),
            "TIMESTAMP" | "DATETIME" => Ok((DataType::Timestamp, false)),
            "TEXT" | "VARCHAR" | "CHAR" | "STRING" => Ok((DataType::Text, false)),
            "BLOB" | "BYTEA" | "BINARY" => Ok((DataType::Blob, false)),
            "JSON" | "JSONB" => Ok((DataType::Jsonb, false)),
            other => Err(DovetailError::InvalidSchema(format!(
                "Unknown SQL data type '{}'",
                other
            ))),
        }
    }

    fn parse_literal(&mut self) -> Result<Literal> {
        if self.consume_kw("NULL") {
            return Ok(Literal::Null);
        }
        if self.consume_kw("TRUE") {
            return Ok(Literal::Bool(true));
        }
        if self.consume_kw("FALSE") {
            return Ok(Literal::Bool(false));
        }
        if self.peek() == &Token::Minus {
            self.advance();
            return match self.advance() {
                Token::Int(n) => Ok(Literal::Int(-n)),
                Token::Float(f) => Ok(Literal::Float(-f)),
                other => Err(DovetailError::InvalidArgument(format!(
                    "Expected number after '-' in DEFAULT, got {:?}",
                    other
                ))),
            };
        }
        match self.advance() {
            Token::Int(n) => Ok(Literal::Int(n)),
            Token::Float(f) => Ok(Literal::Float(f)),
            Token::String(s) => Ok(Literal::String(s)),
            other => Err(DovetailError::InvalidArgument(format!(
                "Expected literal value, got {:?}",
                other
            ))),
        }
    }

    fn parse_column_def(&mut self) -> Result<SqlColumnDef> {
        let col_name = self.expect_ident()?;
        let (data_type, is_serial) = self.parse_data_type()?;
        let mut nullable = !is_serial;
        let mut primary_key = false;
        let mut unique = false;
        let mut auto_increment = is_serial;
        let mut default_val = None;

        loop {
            if self.consume_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                primary_key = true;
                nullable = false;
            } else if self.consume_kw("NOT") {
                self.expect_kw("NULL")?;
                nullable = false;
            } else if self.consume_kw("NULL") {
                nullable = true;
            } else if self.consume_kw("UNIQUE") {
                unique = true;
            } else if self.consume_kw("AUTO_INCREMENT") || self.consume_kw("AUTOINCREMENT") {
                auto_increment = true;
                nullable = false;
            } else if self.consume_kw("DEFAULT") {
                default_val = Some(self.parse_literal()?);
            } else {
                break;
            }
        }
        Ok(SqlColumnDef {
            name: col_name,
            data_type,
            nullable,
            primary_key,
            unique,
            auto_increment,
            default_val,
        })
    }

    fn parse_create_table(&mut self) -> Result<Statement> {
        let if_not_exists = if self.consume_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.expect_ident()?;
        self.expect_token(Token::LParen)?;

        let mut columns = Vec::new();
        loop {
            columns.push(self.parse_column_def()?);
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        self.expect_token(Token::RParen)?;

        Ok(Statement::CreateTable(CreateTableStmt {
            name,
            if_not_exists,
            columns,
        }))
    }

    fn parse_alter_table(&mut self) -> Result<Statement> {
        self.expect_kw("TABLE")?;
        let name = self.expect_ident()?;
        if self.consume_kw("ADD") {
            let _ = self.consume_kw("COLUMN");
            let col = self.parse_column_def()?;
            Ok(Statement::AlterTable {
                name,
                op: AlterTableOp::AddColumn(col),
            })
        } else if self.consume_kw("DROP") {
            let _ = self.consume_kw("COLUMN");
            let col_name = self.expect_ident()?;
            Ok(Statement::AlterTable {
                name,
                op: AlterTableOp::DropColumn(col_name),
            })
        } else {
            Err(DovetailError::InvalidArgument(
                "Expected ADD COLUMN or DROP COLUMN after ALTER TABLE".into(),
            ))
        }
    }

    fn parse_create_index(&mut self) -> Result<Statement> {
        let _ = if self.consume_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.expect_ident()?;
        self.expect_kw("ON")?;
        let table_name = self.expect_ident()?;

        let method = if self.consume_kw("USING") {
            let m = self.expect_ident()?;
            match m.to_ascii_uppercase().as_str() {
                "GIN" => IndexMethod::Gin,
                "BTREE" => IndexMethod::BTree,
                "FTS" | "FTS5" => IndexMethod::Fts,
                other => {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Unsupported index method '{}'",
                        other
                    )));
                }
            }
        } else {
            IndexMethod::BTree
        };

        self.expect_token(Token::LParen)?;
        let target = if self.peek() == &Token::LParen {
            self.advance();
            let expr = self.parse_expr()?;
            self.expect_token(Token::RParen)?;
            match expr {
                Expr::BinaryOp {
                    left,
                    op: BinaryOp::JsonArrowText | BinaryOp::JsonArrow | BinaryOp::JsonHashText,
                    right,
                } => {
                    let col = match *left {
                        Expr::Column { name, .. } => name,
                        _ => {
                            return Err(DovetailError::InvalidArgument(
                                "Expression index LHS must be a JSON column".into(),
                            ));
                        }
                    };
                    let path = match *right {
                        Expr::Literal(Literal::String(p)) => p,
                        _ => {
                            return Err(DovetailError::InvalidArgument(
                                "Expression index RHS must be a JSON path string".into(),
                            ));
                        }
                    };
                    IndexTarget::JsonPathExpr { column: col, path }
                }
                _ => {
                    return Err(DovetailError::InvalidArgument(
                        "Unsupported expression index target; use ((col ->> '$.path'))".into(),
                    ));
                }
            }
        } else {
            let expr = self.parse_expr()?;
            match expr {
                Expr::Column { name, .. } => IndexTarget::Column(name),
                Expr::BinaryOp {
                    left,
                    op: BinaryOp::JsonArrowText | BinaryOp::JsonArrow | BinaryOp::JsonHashText,
                    right,
                } => {
                    let col = match *left {
                        Expr::Column { name, .. } => name,
                        _ => {
                            return Err(DovetailError::InvalidArgument(
                                "JSON index LHS must be a column".into(),
                            ));
                        }
                    };
                    let path = match *right {
                        Expr::Literal(Literal::String(p)) => p,
                        _ => {
                            return Err(DovetailError::InvalidArgument(
                                "JSON index RHS must be a path string".into(),
                            ));
                        }
                    };
                    IndexTarget::JsonPathExpr { column: col, path }
                }
                _ => {
                    return Err(DovetailError::InvalidArgument(
                        "Unsupported CREATE INDEX target".into(),
                    ));
                }
            }
        };
        self.expect_token(Token::RParen)?;

        Ok(Statement::CreateIndex(CreateIndexStmt {
            name,
            table_name,
            method,
            target,
        }))
    }

    fn parse_insert(&mut self) -> Result<Statement> {
        let or_replace = if self.consume_kw("OR") {
            self.expect_kw("REPLACE")?;
            true
        } else {
            false
        };
        self.expect_kw("INTO")?;
        let table_name = self.expect_ident()?;

        let columns = if self.peek() == &Token::LParen {
            self.advance();
            let mut cols = Vec::new();
            loop {
                cols.push(self.expect_ident()?);
                if self.peek() == &Token::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect_token(Token::RParen)?;
            Some(cols)
        } else {
            None
        };

        self.expect_kw("VALUES")?;
        let mut values = Vec::new();
        loop {
            self.expect_token(Token::LParen)?;
            let mut row = Vec::new();
            loop {
                row.push(self.parse_expr()?);
                if self.peek() == &Token::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect_token(Token::RParen)?;
            values.push(row);
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }

        Ok(Statement::Insert(InsertStmt {
            table_name,
            columns,
            values,
            or_replace,
        }))
    }

    fn parse_update(&mut self) -> Result<Statement> {
        let table_name = self.expect_ident()?;
        self.expect_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.expect_ident()?;
            self.expect_token(Token::Eq)?;
            let expr = self.parse_expr()?;
            assignments.push((col, expr));
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        let where_clause = if self.consume_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Update(UpdateStmt {
            table_name,
            assignments,
            where_clause,
        }))
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_kw("FROM")?;
        let table_name = self.expect_ident()?;
        let where_clause = if self.consume_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Delete(DeleteStmt {
            table_name,
            where_clause,
        }))
    }

    fn parse_select(&mut self) -> Result<SelectStmt> {
        // Optional CTEs: `WITH name AS (SELECT ...), name2 AS (SELECT ...)`
        let mut ctes = Vec::new();
        if self.consume_kw("WITH") {
            loop {
                let name = self.expect_ident()?;
                self.expect_kw("AS")?;
                self.expect_token(Token::LParen)?;
                let query = self.parse_select()?;
                self.expect_token(Token::RParen)?;
                ctes.push(CteDef { name, query });
                if self.peek() == &Token::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        let mut stmt = self.parse_select_set_chain()?;
        stmt.ctes = ctes;

        // Trailing ORDER BY / LIMIT / OFFSET (applies to the full query or combined set operation result)
        if self.consume_kw("ORDER") {
            self.expect_kw("BY")?;
            stmt.order_by = self.parse_order_by_list()?;
        }
        if self.consume_kw("LIMIT") {
            stmt.limit = Some(self.parse_usize_literal("LIMIT")?);
        }
        if self.consume_kw("OFFSET") {
            stmt.offset = Some(self.parse_usize_literal("OFFSET")?);
        }

        Ok(stmt)
    }

    fn parse_select_set_chain(&mut self) -> Result<SelectStmt> {
        let mut stmt = self.parse_select_core()?;

        // Optional Set Operations: UNION [ALL], INTERSECT [ALL], EXCEPT [ALL]
        let set_op_kind = if self.consume_kw("UNION") {
            Some(SetOpKind::Union)
        } else if self.consume_kw("INTERSECT") {
            Some(SetOpKind::Intersect)
        } else if self.consume_kw("EXCEPT") {
            Some(SetOpKind::Except)
        } else {
            None
        };

        if let Some(op) = set_op_kind {
            let all = self.consume_kw("ALL");
            let right = Box::new(self.parse_select_set_chain()?);
            stmt.set_op = Some(SetOperation { op, all, right });
        }

        Ok(stmt)
    }

    fn parse_select_core(&mut self) -> Result<SelectStmt> {
        self.expect_kw("SELECT")?;
        let distinct = self.consume_kw("DISTINCT");

        // Projection list
        let mut projection = Vec::new();
        loop {
            if self.peek() == &Token::Star {
                self.advance();
                projection.push(SelectItem::Wildcard);
            } else if matches!(self.peek(), Token::Ident(_))
                && self.peek_next() == &Token::Dot
                && self.tokens.get(self.pos + 2) == Some(&Token::Star)
            {
                let tbl = self.expect_ident()?;
                self.advance(); // .
                self.advance(); // *
                projection.push(SelectItem::QualifiedWildcard(tbl));
            } else {
                let expr = self.parse_expr()?;
                let alias = if self.consume_kw("AS") {
                    Some(self.expect_ident()?)
                } else if matches!(self.peek(), Token::Ident(s) if !is_select_boundary(s)) {
                    Some(self.expect_ident()?)
                } else {
                    None
                };
                projection.push(SelectItem::Expr { expr, alias });
            }

            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }

        // FROM & JOINs
        let mut from = None;
        let mut joins = Vec::new();
        if self.consume_kw("FROM") {
            from = Some(self.parse_table_factor()?);

            loop {
                let join_type = if self.consume_kw("INNER") {
                    self.expect_kw("JOIN")?;
                    JoinType::Inner
                } else if self.consume_kw("LEFT") {
                    let _ = self.consume_kw("OUTER");
                    self.expect_kw("JOIN")?;
                    JoinType::Left
                } else if self.consume_kw("RIGHT") {
                    let _ = self.consume_kw("OUTER");
                    self.expect_kw("JOIN")?;
                    JoinType::Right
                } else if self.consume_kw("CROSS") {
                    self.expect_kw("JOIN")?;
                    JoinType::Cross
                } else if self.consume_kw("JOIN") {
                    JoinType::Inner
                } else if self.peek() == &Token::Comma {
                    self.advance();
                    JoinType::Cross
                } else {
                    break;
                };

                let right = self.parse_table_factor()?;
                let on = if self.consume_kw("ON") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                joins.push(JoinClause {
                    join_type,
                    right,
                    on,
                });
            }
        }

        // WHERE
        let where_clause = if self.consume_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        // GROUP BY
        let mut group_by = Vec::new();
        if self.consume_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(self.parse_expr()?);
                if self.peek() == &Token::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        // HAVING
        let having = if self.consume_kw("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        Ok(SelectStmt {
            ctes: Vec::new(),
            distinct,
            projection,
            from,
            joins,
            where_clause,
            group_by,
            having,
            set_op: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
        })
    }

    fn parse_order_by_list(&mut self) -> Result<Vec<OrderByExpr>> {
        let mut order_by = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            let desc = if self.consume_kw("DESC") {
                true
            } else {
                let _ = self.consume_kw("ASC");
                false
            };
            order_by.push(OrderByExpr { expr, desc });
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        Ok(order_by)
    }

    fn parse_usize_literal(&mut self, clause: &str) -> Result<usize> {
        match self.advance() {
            Token::Int(n) if n >= 0 => Ok(n as usize),
            other => Err(DovetailError::InvalidArgument(format!(
                "Expected non-negative integer after {}, got {:?}",
                clause, other
            ))),
        }
    }

    fn parse_table_factor(&mut self) -> Result<TableFactor> {
        let lateral = self.consume_kw("LATERAL");

        // Derived table subquery: `(SELECT ...) [AS] alias`
        if self.peek() == &Token::LParen {
            self.advance();
            let query = Box::new(self.parse_select()?);
            self.expect_token(Token::RParen)?;
            let _ = self.consume_kw("AS");
            let alias = self.expect_ident()?;
            return Ok(TableFactor::Subquery { query, alias });
        }

        let name = self.expect_ident()?;

        // Table-valued function: `jsonb_each(doc)` / `jsonb_array_elements(o.doc -> 'items') AS item`
        if self.peek() == &Token::LParen {
            self.advance();
            let mut args = Vec::new();
            if self.peek() != &Token::RParen {
                loop {
                    args.push(self.parse_expr()?);
                    if self.peek() == &Token::Comma {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            self.expect_token(Token::RParen)?;
            let alias = if self.consume_kw("AS") {
                Some(self.expect_ident()?)
            } else if matches!(self.peek(), Token::Ident(s) if !is_table_alias_boundary(s)) {
                Some(self.expect_ident()?)
            } else {
                None
            };
            return Ok(TableFactor::TableFunction {
                name: name.to_ascii_lowercase(),
                args,
                alias,
                lateral,
            });
        }

        let alias = if self.consume_kw("AS") {
            Some(self.expect_ident()?)
        } else if matches!(self.peek(), Token::Ident(s) if !is_table_alias_boundary(s)) {
            Some(self.expect_ident()?)
        } else {
            None
        };
        Ok(TableFactor::Table { name, alias })
    }

    // ---------- Expression Precedence Climbing ----------

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_and()?;
        while self.consume_kw("OR") {
            let rhs = self.parse_and()?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op: BinaryOp::Or,
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_not()?;
        while self.consume_kw("AND") {
            let rhs = self.parse_not()?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op: BinaryOp::And,
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_not(&mut self) -> Result<Expr> {
        if self.consume_kw("NOT") {
            if self.consume_kw("EXISTS") {
                self.expect_token(Token::LParen)?;
                let subquery = Box::new(self.parse_select()?);
                self.expect_token(Token::RParen)?;
                return Ok(Expr::Exists {
                    subquery,
                    negated: true,
                });
            }
            let expr = self.parse_not()?;
            Ok(Expr::UnaryOp {
                op: UnaryOp::Not,
                expr: Box::new(expr),
            })
        } else {
            self.parse_comparison()
        }
    }

    fn parse_comparison(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_concat()?;

        loop {
            if self.consume_kw("IS") {
                let negated = self.consume_kw("NOT");
                self.expect_kw("NULL")?;
                lhs = Expr::IsNull {
                    expr: Box::new(lhs),
                    negated,
                };
                continue;
            }

            let negated = self.consume_kw("NOT");
            if self.consume_kw("IN") {
                self.expect_token(Token::LParen)?;
                if self.peek_kw("SELECT") || self.peek_kw("WITH") {
                    let subquery = Box::new(self.parse_select()?);
                    self.expect_token(Token::RParen)?;
                    lhs = Expr::InSubquery {
                        expr: Box::new(lhs),
                        subquery,
                        negated,
                    };
                } else {
                    let mut list = Vec::new();
                    loop {
                        list.push(self.parse_expr()?);
                        if self.peek() == &Token::Comma {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    self.expect_token(Token::RParen)?;
                    lhs = Expr::InList {
                        expr: Box::new(lhs),
                        list,
                        negated,
                    };
                }
                continue;
            }
            if self.consume_kw("BETWEEN") {
                let low = self.parse_concat()?;
                self.expect_kw("AND")?;
                let high = self.parse_concat()?;
                lhs = Expr::Between {
                    expr: Box::new(lhs),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                };
                continue;
            }
            if self.consume_kw("LIKE") {
                let pattern = self.parse_concat()?;
                lhs = Expr::Like {
                    expr: Box::new(lhs),
                    pattern: Box::new(pattern),
                    negated,
                    case_insensitive: false,
                };
                continue;
            }
            if self.consume_kw("ILIKE") {
                let pattern = self.parse_concat()?;
                lhs = Expr::Like {
                    expr: Box::new(lhs),
                    pattern: Box::new(pattern),
                    negated,
                    case_insensitive: true,
                };
                continue;
            }
            if negated {
                return Err(DovetailError::InvalidArgument(
                    "Expected IN, BETWEEN, LIKE, or ILIKE after NOT".into(),
                ));
            }

            let op = match self.peek() {
                Token::Eq => BinaryOp::Eq,
                Token::Ne => BinaryOp::Ne,
                Token::Lt => BinaryOp::Lt,
                Token::Le => BinaryOp::Le,
                Token::Gt => BinaryOp::Gt,
                Token::Ge => BinaryOp::Ge,
                Token::Contains => BinaryOp::JsonContains,
                Token::ContainedBy => BinaryOp::JsonContainedBy,
                Token::Question => BinaryOp::JsonKeyExists,
                Token::QuestionPipe => BinaryOp::JsonAnyKey,
                Token::QuestionAmp => BinaryOp::JsonAllKeys,
                Token::PathExists => BinaryOp::JsonPathExists,
                Token::PathMatch => BinaryOp::JsonPathMatch,
                _ => break,
            };
            self.advance();
            let rhs = self.parse_concat()?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_concat(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_additive()?;
        loop {
            let op = match self.peek() {
                Token::Concat => BinaryOp::Concat,
                Token::HashMinus => BinaryOp::JsonDeletePath,
                _ => break,
            };
            self.advance();
            let rhs = self.parse_additive()?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_additive(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_multiplicative()?;
        loop {
            let op = match self.peek() {
                Token::Plus => BinaryOp::Add,
                Token::Minus => BinaryOp::Sub,
                _ => break,
            };
            self.advance();
            let rhs = self.parse_multiplicative()?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_json_extract()?;
        loop {
            let op = match self.peek() {
                Token::Star => BinaryOp::Mul,
                Token::Slash => BinaryOp::Div,
                Token::Percent => BinaryOp::Mod,
                _ => break,
            };
            self.advance();
            let rhs = self.parse_json_extract()?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_json_extract(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_cast()?;
        loop {
            let op = match self.peek() {
                Token::Arrow => BinaryOp::JsonArrow,
                Token::DoubleArrow => BinaryOp::JsonArrowText,
                Token::HashArrow => BinaryOp::JsonHashArrow,
                Token::HashDoubleArrow => BinaryOp::JsonHashText,
                _ => break,
            };
            self.advance();
            let rhs = self.parse_cast()?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_cast(&mut self) -> Result<Expr> {
        let mut expr = self.parse_unary()?;
        while self.peek() == &Token::DoubleColon {
            self.advance();
            let (dt, _) = self.parse_data_type()?;
            expr = Expr::Cast {
                expr: Box::new(expr),
                data_type: dt,
            };
        }
        Ok(expr)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        if self.peek() == &Token::Minus {
            self.advance();
            let e = self.parse_unary()?;
            return Ok(Expr::UnaryOp {
                op: UnaryOp::Neg,
                expr: Box::new(e),
            });
        }
        if self.peek() == &Token::Plus {
            self.advance();
            return self.parse_unary();
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        if self.consume_kw("NULL") {
            return Ok(Expr::Literal(Literal::Null));
        }
        if self.consume_kw("TRUE") {
            return Ok(Expr::Literal(Literal::Bool(true)));
        }
        if self.consume_kw("FALSE") {
            return Ok(Expr::Literal(Literal::Bool(false)));
        }
        if self.consume_kw("EXISTS") {
            self.expect_token(Token::LParen)?;
            let subquery = Box::new(self.parse_select()?);
            self.expect_token(Token::RParen)?;
            return Ok(Expr::Exists {
                subquery,
                negated: false,
            });
        }
        if self.consume_kw("CASE") {
            let operand = if !self.peek_kw("WHEN") {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            let mut when_then = Vec::new();
            while self.consume_kw("WHEN") {
                let w = self.parse_expr()?;
                self.expect_kw("THEN")?;
                let t = self.parse_expr()?;
                when_then.push((w, t));
            }
            let else_expr = if self.consume_kw("ELSE") {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            self.expect_kw("END")?;
            return Ok(Expr::Case {
                operand,
                when_then,
                else_expr,
            });
        }
        if self.consume_kw("CAST") {
            self.expect_token(Token::LParen)?;
            let expr = self.parse_expr()?;
            self.expect_kw("AS")?;
            let (dt, _) = self.parse_data_type()?;
            self.expect_token(Token::RParen)?;
            return Ok(Expr::Cast {
                expr: Box::new(expr),
                data_type: dt,
            });
        }

        match self.advance() {
            Token::Int(n) => Ok(Expr::Literal(Literal::Int(n))),
            Token::Float(f) => Ok(Expr::Literal(Literal::Float(f))),
            Token::String(s) => Ok(Expr::Literal(Literal::String(s))),
            Token::Param(idx) => Ok(Expr::Param(idx)),
            Token::LParen => {
                // Scalar subquery `(SELECT ...)` vs parenthesized expression `(a + b)`
                if self.peek_kw("SELECT") || self.peek_kw("WITH") {
                    let sub = Box::new(self.parse_select()?);
                    self.expect_token(Token::RParen)?;
                    return Ok(Expr::ScalarSubquery(sub));
                }
                let mut e = self.parse_expr()?;
                self.expect_token(Token::RParen)?;
                while self.peek() == &Token::DoubleColon {
                    self.advance();
                    let (dt, _) = self.parse_data_type()?;
                    e = Expr::Cast {
                        expr: Box::new(e),
                        data_type: dt,
                    };
                }
                Ok(e)
            }
            Token::Ident(name) => {
                if self.peek() == &Token::LParen {
                    self.advance();
                    let distinct = self.consume_kw("DISTINCT");
                    let mut args = Vec::new();
                    if self.peek() != &Token::RParen {
                        loop {
                            if self.peek() == &Token::Star {
                                self.advance();
                                args.push(Expr::Column {
                                    table: None,
                                    name: "*".into(),
                                });
                            } else {
                                args.push(self.parse_expr()?);
                            }
                            if self.peek() == &Token::Comma {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect_token(Token::RParen)?;
                    return Ok(Expr::Function {
                        name: name.to_ascii_lowercase(),
                        args,
                        distinct,
                    });
                }

                if self.peek() == &Token::Dot {
                    self.advance();
                    let col = self.expect_ident()?;
                    return Ok(Expr::Column {
                        table: Some(name),
                        name: col,
                    });
                }

                Ok(Expr::Column { table: None, name })
            }
            other => Err(DovetailError::InvalidArgument(format!(
                "Unexpected token in expression: {:?}",
                other
            ))),
        }
    }
}

fn is_select_boundary(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "FROM"
            | "WHERE"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
    )
}

fn is_table_alias_boundary(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "ON" | "WHERE"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "CROSS"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
    )
}
