use dovetail_common::{DovetailError, Result, SqlType};

use super::Parser;
use crate::ast::*;
use crate::lexer::{tokens_to_sql, Token};

impl Parser {
    pub(super) fn parse_cascade(&mut self) -> bool {
        let cascade = self.consume_kw("CASCADE");
        if !cascade {
            self.consume_kw("RESTRICT");
        }
        cascade
    }

    pub(super) fn parse_create(&mut self) -> Result<Statement> {
        let or_replace = self.consume_kws(&["OR", "REPLACE"]);
        let temporary = self.consume_kw("TEMP") || self.consume_kw("TEMPORARY");
        if self.consume_kw("UNLOGGED") {
            return Err(DovetailError::unsupported("an UNLOGGED table"));
        }
        if self.consume_kw("TABLE") {
            return self.parse_create_table(temporary);
        }
        if self.consume_kw("VIEW") {
            if temporary {
                return Err(DovetailError::unsupported("a temporary view"));
            }
            let name = self.parse_qualified_name()?;
            let columns = match self.peek() {
                Token::LParen => self.parse_ident_list()?,
                _ => vec![],
            };
            self.expect_kw("AS")?;
            let start = self.position();
            let query = Box::new(self.parse_select()?);
            let sql = self.text_since(start);
            if self.peek_kw("WITH") {
                return Err(DovetailError::unsupported("WITH CHECK OPTION"));
            }
            return Ok(Statement::CreateView { name, or_replace, columns, query, sql });
        }
        if self.consume_kw("TRIGGER") {
            return self.parse_create_trigger();
        }
        let unique = self.consume_kw("UNIQUE");
        if self.consume_kw("INDEX") {
            return self.parse_create_index(unique);
        }
        match self.peek().clone() {
            Token::Ident(what) if !unique => Err(DovetailError::unsupported(format!("CREATE {}", what.to_uppercase()))),
            _ => Err(self.unexpected()),
        }
    }

    pub(super) fn parse_drop(&mut self) -> Result<Statement> {
        let what = self.parse_label()?.to_ascii_uppercase();
        if !matches!(what.as_str(), "TABLE" | "VIEW" | "INDEX" | "TRIGGER") {
            return Err(DovetailError::unsupported(format!("DROP {what}")));
        }
        if what == "INDEX" {
            self.consume_kw("CONCURRENTLY");
        }
        let if_exists = self.parse_if_exists();
        if what == "TRIGGER" {
            let name = self.expect_ident()?;
            if self.consume_kw("ON") {
                self.parse_qualified_name()?;
            }
            self.parse_cascade();
            return Ok(Statement::DropTrigger { name, if_exists });
        }
        let names = self.comma_list(|p| p.parse_qualified_name())?;
        let cascade = self.parse_cascade();
        Ok(match what.as_str() {
            "TABLE" => Statement::DropTable { names, if_exists, cascade },
            "VIEW" => Statement::DropView { names, if_exists, cascade },
            _ => Statement::DropIndex { names, if_exists },
        })
    }

    fn parse_stored_expr(&mut self) -> Result<StoredExpr> {
        let start = self.position();
        let expr = self.parse_expr()?;
        Ok(StoredExpr { expr, sql: self.text_since(start) })
    }

    /// The value after `DEFAULT`, which ends before `NOT NULL` and the like.
    fn parse_default(&mut self) -> Result<Option<StoredExpr>> {
        let start = self.position();
        // An operator may follow a value but `NOT` may not, so the expression ends in the right place.
        let expr = self.parse_expr()?;
        if expr == Expr::Literal(Literal::Null) {
            return Ok(None);
        }
        Ok(Some(StoredExpr { expr, sql: self.text_since(start) }))
    }

    fn parse_create_table(&mut self, temporary: bool) -> Result<Statement> {
        let if_not_exists = self.parse_if_not_exists();
        let name = self.parse_qualified_name()?;
        let mut stmt = CreateTableStmt {
            name,
            if_not_exists,
            temporary,
            columns: vec![],
            constraints: vec![],
            as_query: None,
            as_columns: vec![],
            with_data: true,
        };
        let names_only = matches!(self.peek_at(2), Token::Comma | Token::RParen);
        if self.peek() == &Token::LParen && names_only {
            let start = self.position();
            stmt.as_columns = self.parse_ident_list()?;
            if !self.peek_kw("AS") {
                self.rewind(start);
                stmt.as_columns.clear();
            }
        }
        if self.consume_kw("AS") {
            stmt.as_query = Some(Box::new(self.parse_select()?));
            if self.consume_kw("WITH") {
                stmt.with_data = !self.consume_kw("NO");
                self.expect_kw("DATA")?;
            }
            return Ok(Statement::CreateTable(stmt));
        }
        self.expect_token(Token::LParen)?;
        if self.peek() != &Token::RParen {
            loop {
                let constraint = ["CONSTRAINT", "FOREIGN", "PRIMARY", "UNIQUE", "CHECK", "EXCLUDE"];
                if self.peek_kw("LIKE") {
                    return Err(DovetailError::unsupported("CREATE TABLE .. (LIKE ..)"));
                }
                if constraint.iter().any(|kw| self.peek_kw(kw)) {
                    let constraint = self.parse_table_constraint()?;
                    stmt.constraints.push(constraint);
                } else {
                    let column = self.parse_column_def(&mut stmt.constraints)?;
                    stmt.columns.push(column);
                }
                if !self.consume_token(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect_token(Token::RParen)?;
        // SQLite's options; the row number of a table without a primary key is never visible here.
        if !self.consume_kws(&["WITHOUT", "ROWID"]) {
            self.consume_kw("STRICT");
        }
        if temporary && self.consume_kws(&["ON", "COMMIT"]) && !self.consume_kws(&["PRESERVE", "ROWS"]) {
            return Err(DovetailError::unsupported("ON COMMIT DROP and DELETE ROWS"));
        }
        for clause in ["INHERITS", "PARTITION", "WITH", "TABLESPACE", "USING"] {
            if self.peek_kw(clause) {
                return Err(DovetailError::unsupported(format!("CREATE TABLE .. {clause}")));
            }
        }
        Ok(Statement::CreateTable(stmt))
    }

    fn parse_column_def(&mut self, constraints: &mut Vec<TableConstraint>) -> Result<SqlColumnDef> {
        let name = self.expect_ident()?;
        let serial = matches!(self.peek(), Token::Ident(t)
            if ["SERIAL", "SERIAL2", "SERIAL4", "SERIAL8", "BIGSERIAL", "SMALLSERIAL"].iter().any(|s| s.eq_ignore_ascii_case(t)));
        // SQLite allows a column without a type.
        let ty = match self.peek() {
            Token::Comma | Token::RParen => SqlType::Text,
            _ => self.parse_type()?,
        };
        let mut column = SqlColumnDef {
            name: name.clone(),
            ty,
            nullable: !serial,
            auto_increment: serial,
            identity_always: false,
            default: None,
            generated: None,
        };
        let mut not_null = None;
        loop {
            let constraint = match self.consume_kw("CONSTRAINT") {
                true => Some(self.expect_ident()?),
                false => None,
            };
            let mut add = |kind| constraints.push(TableConstraint { name: constraint.clone(), kind });
            if self.consume_kws(&["PRIMARY", "KEY"]) {
                let _ = self.consume_kw("ASC") || self.consume_kw("DESC");
                add(ConstraintKind::PrimaryKey(vec![name.clone()]));
                column.nullable = false;
            } else if self.consume_kws(&["NOT", "NULL"]) {
                if not_null == Some(false) {
                    return Err(DovetailError::syntax(format!("conflicting NULL/NOT NULL declarations for column \"{name}\"")));
                }
                not_null = Some(true);
                column.nullable = false;
            } else if self.consume_kw("NULL") {
                if not_null == Some(true) {
                    return Err(DovetailError::syntax(format!("conflicting NULL/NOT NULL declarations for column \"{name}\"")));
                }
                not_null = Some(false);
            } else if self.consume_kw("UNIQUE") {
                let nulls_not_distinct = self.parse_nulls_distinct();
                add(ConstraintKind::Unique { columns: vec![name.clone()], nulls_not_distinct });
            } else if self.consume_kw("AUTO_INCREMENT") || self.consume_kw("AUTOINCREMENT") {
                column.auto_increment = true;
                column.nullable = false;
            } else if self.consume_kw("DEFAULT") {
                if column.default.is_some() {
                    return Err(DovetailError::syntax(format!("multiple default values specified for column \"{name}\"")));
                }
                column.default = self.parse_default()?;
            } else if self.consume_kw("GENERATED") {
                let always = self.consume_kw("ALWAYS");
                if !always {
                    self.expect_kw("BY")?;
                    self.expect_kw("DEFAULT")?;
                }
                self.expect_kw("AS")?;
                if self.consume_kw("IDENTITY") {
                    if self.peek() == &Token::LParen {
                        return Err(DovetailError::unsupported("a sequence option"));
                    }
                    if !column.ty.is_integer() {
                        let message = "identity column type must be smallint, integer, or bigint";
                        return Err(DovetailError::sql("22023", message));
                    }
                    column.auto_increment = true;
                    column.identity_always = always;
                    column.nullable = false;
                } else {
                    self.expect_token(Token::LParen)?;
                    column.generated = Some(self.parse_stored_expr()?);
                    self.expect_token(Token::RParen)?;
                    if !self.consume_kw("STORED") {
                        return Err(DovetailError::unsupported("a generated column that is not STORED"));
                    }
                }
            } else if self.consume_kw("CHECK") {
                add(self.parse_check()?);
            } else if self.consume_kw("REFERENCES") {
                add(self.parse_references(vec![name.clone()])?);
            } else if self.consume_kw("COLLATE") {
                let collation = self.parse_qualified_name()?;
                check_collation(&collation)?;
            } else if constraint.is_some() {
                return Err(self.unexpected());
            } else {
                return Ok(column);
            }
        }
    }

    fn parse_nulls_distinct(&mut self) -> bool {
        self.consume_kws(&["NULLS", "DISTINCT"]);
        self.consume_kws(&["NULLS", "NOT", "DISTINCT"])
    }

    fn parse_check(&mut self) -> Result<ConstraintKind> {
        self.expect_token(Token::LParen)?;
        let check = self.parse_stored_expr()?;
        self.expect_token(Token::RParen)?;
        if self.consume_kws(&["NOT", "VALID"]) {
            return Err(DovetailError::unsupported("NOT VALID"));
        }
        Ok(ConstraintKind::Check(check))
    }

    fn parse_table_constraint(&mut self) -> Result<TableConstraint> {
        let name = match self.consume_kw("CONSTRAINT") {
            true => Some(self.expect_ident()?),
            false => None,
        };
        let kind = if self.consume_kws(&["PRIMARY", "KEY"]) {
            ConstraintKind::PrimaryKey(self.parse_ident_list()?)
        } else if self.consume_kw("UNIQUE") {
            let nulls_not_distinct = self.parse_nulls_distinct();
            ConstraintKind::Unique { columns: self.parse_ident_list()?, nulls_not_distinct }
        } else if self.consume_kw("CHECK") {
            self.parse_check()?
        } else if self.consume_kws(&["FOREIGN", "KEY"]) {
            let columns = self.parse_ident_list()?;
            self.expect_kw("REFERENCES")?;
            self.parse_references(columns)?
        } else if self.peek_kw("EXCLUDE") {
            return Err(DovetailError::unsupported("an EXCLUDE constraint"));
        } else {
            return Err(self.unexpected());
        };
        Ok(TableConstraint { name, kind })
    }

    fn parse_references(&mut self, columns: Vec<String>) -> Result<ConstraintKind> {
        let ref_table = self.parse_qualified_name()?;
        let ref_columns = match self.peek() {
            Token::LParen => self.parse_ident_list()?,
            _ => vec![],
        };
        if !ref_columns.is_empty() && ref_columns.len() != columns.len() {
            let message = "number of referencing and referenced columns for foreign key disagree";
            return Err(DovetailError::sql("42830", message));
        }
        let (mut on_delete, mut on_update) = (ForeignKeyAction::NoAction, ForeignKeyAction::NoAction);
        loop {
            if self.consume_kws(&["ON", "DELETE"]) {
                on_delete = self.parse_foreign_key_action()?;
            } else if self.consume_kws(&["ON", "UPDATE"]) {
                on_update = self.parse_foreign_key_action()?;
            } else if self.consume_kw("MATCH") {
                if !self.consume_kw("SIMPLE") {
                    return Err(DovetailError::unsupported("MATCH FULL"));
                }
            } else if self.consume_kws(&["NOT", "DEFERRABLE"]) || self.consume_kws(&["INITIALLY", "IMMEDIATE"]) {
                // This is how all constraints are checked.
            } else if self.peek_kw("DEFERRABLE") || self.peek_kw("INITIALLY") {
                return Err(DovetailError::unsupported("a DEFERRABLE constraint"));
            } else if self.consume_kws(&["NOT", "VALID"]) {
                return Err(DovetailError::unsupported("NOT VALID"));
            } else {
                return Ok(ConstraintKind::ForeignKey { columns, ref_table, ref_columns, on_delete, on_update });
            }
        }
    }

    fn parse_foreign_key_action(&mut self) -> Result<ForeignKeyAction> {
        Ok(if self.consume_kw("CASCADE") {
            ForeignKeyAction::Cascade
        } else if self.consume_kws(&["SET", "NULL"]) {
            ForeignKeyAction::SetNull
        } else if self.consume_kws(&["SET", "DEFAULT"]) {
            ForeignKeyAction::SetDefault
        } else if self.consume_kw("RESTRICT") {
            ForeignKeyAction::Restrict
        } else if self.consume_kws(&["NO", "ACTION"]) {
            ForeignKeyAction::NoAction
        } else {
            return Err(self.unexpected());
        })
    }

    /// The body is SQLite's: `BEGIN statement; .. END`.
    fn parse_create_trigger(&mut self) -> Result<Statement> {
        let if_not_exists = self.parse_if_not_exists();
        let name = self.expect_ident()?;
        let timing = if self.consume_kw("BEFORE") {
            TriggerTiming::Before
        } else {
            self.expect_kw("AFTER")?;
            TriggerTiming::After
        };
        let event = if self.consume_kw("INSERT") {
            TriggerEvent::Insert
        } else if self.consume_kw("UPDATE") {
            TriggerEvent::Update
        } else {
            self.expect_kw("DELETE")?;
            TriggerEvent::Delete
        };
        if self.peek_kw("OF") || self.peek_kw("OR") {
            return Err(DovetailError::unsupported("a trigger for some columns or several events"));
        }
        self.expect_kw("ON")?;
        let table_name = self.parse_qualified_name()?;
        if self.consume_kw("FOR") {
            self.consume_kw("EACH");
            self.expect_kw("ROW")?;
        }
        if self.peek_kw("WHEN") {
            return Err(DovetailError::unsupported("WHEN in a trigger"));
        }
        if self.peek_kw("EXECUTE") {
            return Err(DovetailError::unsupported("a trigger that calls a function"));
        }
        self.expect_kw("BEGIN")?;
        let mut body_sqls = vec![];
        let mut start = self.position();
        let mut case_depth = 0;
        loop {
            let end = self.peek_kw("END") && case_depth == 0;
            if end || self.peek() == &Token::Semicolon {
                if start < self.position() {
                    body_sqls.push(tokens_to_sql(&self.tokens[start..self.position()]).trim().to_owned());
                }
                self.advance();
                start = self.position();
                if end {
                    break;
                }
                continue;
            }
            if self.peek() == &Token::Eof {
                return Err(self.unexpected());
            }
            case_depth += self.peek_kw("CASE") as i32 - self.peek_kw("END") as i32;
            self.advance();
        }
        Ok(Statement::CreateTrigger(CreateTriggerStmt { name, if_not_exists, timing, event, table_name, body_sqls }))
    }

    pub(super) fn parse_alter(&mut self) -> Result<Statement> {
        if self.consume_kw("INDEX") || self.consume_kw("VIEW") || self.consume_kw("SEQUENCE") || !self.consume_kw("TABLE") {
            return Err(DovetailError::unsupported("ALTER for anything but a TABLE"));
        }
        let if_exists = self.parse_if_exists();
        self.consume_kw("ONLY");
        let name = self.parse_qualified_name()?;
        let ops = self.comma_list(|p| p.parse_alter_table_op())?;
        Ok(Statement::AlterTable { name, if_exists, ops })
    }

    fn parse_alter_table_op(&mut self) -> Result<AlterTableOp> {
        if self.consume_kw("ADD") {
            let constraint = ["CONSTRAINT", "FOREIGN", "PRIMARY", "UNIQUE", "CHECK", "EXCLUDE"];
            if constraint.iter().any(|kw| self.peek_kw(kw)) {
                return self.parse_table_constraint().map(AlterTableOp::AddConstraint);
            }
            self.consume_kw("COLUMN");
            let if_not_exists = self.parse_if_not_exists();
            let mut constraints = vec![];
            let column = self.parse_column_def(&mut constraints)?;
            return Ok(AlterTableOp::AddColumn { column, constraints, if_not_exists });
        }
        if self.consume_kw("DROP") {
            let constraint = self.consume_kw("CONSTRAINT");
            if !constraint {
                self.consume_kw("COLUMN");
            }
            let if_exists = self.parse_if_exists();
            let name = self.expect_ident()?;
            let cascade = self.parse_cascade();
            return Ok(match constraint {
                true => AlterTableOp::DropConstraint { name, if_exists },
                false => AlterTableOp::DropColumn { name, if_exists, cascade },
            });
        }
        if self.consume_kw("RENAME") {
            if self.consume_kw("TO") {
                return Ok(AlterTableOp::RenameTable(self.expect_ident()?));
            }
            let constraint = self.consume_kw("CONSTRAINT");
            if !constraint {
                self.consume_kw("COLUMN");
            }
            let old_name = self.expect_ident()?;
            self.expect_kw("TO")?;
            let new_name = self.expect_ident()?;
            return Ok(match constraint {
                true => AlterTableOp::RenameConstraint { old_name, new_name },
                false => AlterTableOp::RenameColumn { old_name, new_name },
            });
        }
        if self.consume_kw("ALTER") {
            self.consume_kw("COLUMN");
            let column = self.expect_ident()?;
            if self.consume_kws(&["SET", "DEFAULT"]) {
                return Ok(AlterTableOp::SetDefault { column, default: self.parse_default()? });
            }
            if self.consume_kws(&["DROP", "DEFAULT"]) {
                return Ok(AlterTableOp::SetDefault { column, default: None });
            }
            if self.consume_kws(&["SET", "NOT", "NULL"]) {
                return Ok(AlterTableOp::SetNullable { column, nullable: false });
            }
            if self.consume_kws(&["DROP", "NOT", "NULL"]) {
                return Ok(AlterTableOp::SetNullable { column, nullable: true });
            }
            if self.consume_kw("TYPE") || self.consume_kws(&["SET", "DATA", "TYPE"]) {
                let ty = self.parse_type()?;
                let using = match self.consume_kw("USING") {
                    true => Some(self.parse_expr()?),
                    false => None,
                };
                return Ok(AlterTableOp::SetType { column, ty, using });
            }
        }
        let word = match self.peek() {
            Token::Ident(word) => word.to_uppercase(),
            _ => return Err(self.unexpected()),
        };
        Err(DovetailError::unsupported(format!("ALTER TABLE .. {word}")))
    }

    fn parse_create_index(&mut self, unique: bool) -> Result<Statement> {
        self.consume_kw("CONCURRENTLY");
        let if_not_exists = self.parse_if_not_exists();
        let name = match self.peek_kw("ON") {
            true => None,
            false => Some(self.parse_qualified_name()?),
        };
        self.expect_kw("ON")?;
        self.consume_kw("ONLY");
        let table_name = self.parse_qualified_name()?;
        let method = match self.consume_kw("USING") {
            false => IndexMethod::BTree,
            true => match self.expect_ident()?.to_ascii_uppercase().as_str() {
                "GIN" => IndexMethod::Gin,
                "BTREE" => IndexMethod::BTree,
                "FTS" | "FTS5" => IndexMethod::Fts,
                other => return Err(DovetailError::unsupported(format!("the index method {other}"))),
            },
        };
        self.expect_token(Token::LParen)?;
        let items = self.comma_list(|p| {
            let expr = p.parse_expr()?;
            // Operator classes such as `text_pattern_ops` choose how to compare, which is one way here.
            if matches!(p.peek(), Token::Ident(s) if s.to_ascii_lowercase().ends_with("_ops")) {
                p.advance();
            }
            // Indexes can be read in both directions.
            let _ = p.consume_kw("ASC") || p.consume_kw("DESC");
            let _ = p.consume_kws(&["NULLS", "FIRST"]) || p.consume_kws(&["NULLS", "LAST"]);
            Ok(expr)
        })?;
        self.expect_token(Token::RParen)?;
        if self.peek_kw("INCLUDE") {
            return Err(DovetailError::unsupported("INCLUDE in an index"));
        }
        if self.parse_nulls_distinct() {
            return Err(DovetailError::unsupported("NULLS NOT DISTINCT"));
        }
        let mut columns = vec![];
        let mut target = None;
        for item in &items {
            match item {
                Expr::Column { name, .. } => columns.push(name.clone()),
                Expr::BinaryOp {
                    left,
                    op: BinaryOp::JsonArrowText | BinaryOp::JsonArrow | BinaryOp::JsonHashText,
                    right,
                } if items.len() == 1 => {
                    if let (Expr::Column { name, .. }, Expr::Literal(Literal::String(path))) = (&**left, &**right) {
                        target = Some(IndexTarget::JsonPathExpr { column: name.clone(), path: path.clone() });
                    }
                }
                _ => {}
            }
        }
        if target.is_none() && columns.len() != items.len() {
            return Err(DovetailError::unsupported("an index on an expression other than (column ->> 'path')"));
        }
        let predicate = match self.consume_kw("WHERE") {
            true => Some(self.parse_stored_expr()?),
            false => None,
        };
        let target = target.unwrap_or(IndexTarget::Columns(columns));
        Ok(Statement::CreateIndex(CreateIndexStmt { name, if_not_exists, table_name, unique, method, target, predicate }))
    }
}

/// Text is always compared by its bytes, which is what these collations do.
fn check_collation(name: &str) -> Result<()> {
    let known = ["C", "POSIX", "default", "BINARY", "pg_catalog.default", "pg_catalog.C", "ucs_basic", "C.UTF-8"];
    match known.contains(&name) {
        true => Ok(()),
        false => Err(DovetailError::unsupported(format!("the collation \"{name}\""))),
    }
}
