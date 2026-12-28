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
        // Such a table is written to the log too, which is only slower.
        if self.consume_kw("UNLOGGED") && !self.peek_kw("TABLE") {
            if self.peek_kw("MATERIALIZED") {
                return Err(DovetailError::sql("0A000", "materialized views cannot be unlogged"));
            }
            return Err(self.unexpected());
        }
        if self.consume_kw("TABLE") {
            return self.parse_create_table(temporary);
        }
        if !or_replace && !temporary && self.consume_kw("DATABASE") {
            return self.parse_create_database();
        }
        if self.peek_kw("MATERIALIZED") && (or_replace || temporary) {
            return Err(self.unexpected());
        }
        if self.consume_kws(&["MATERIALIZED", "VIEW"]) {
            return self.parse_create_materialized();
        }
        let recursive = self.consume_kws(&["RECURSIVE", "VIEW"]);
        if recursive || self.consume_kw("VIEW") {
            if temporary {
                return Err(DovetailError::unsupported("a temporary view"));
            }
            let name = self.parse_qualified_name()?;
            let columns = match self.peek() {
                Token::LParen => self.parse_ident_list()?,
                _ if recursive => return Err(self.unexpected()),
                _ => vec![],
            };
            self.expect_kw("AS")?;
            let start = self.position();
            let mut query = Box::new(self.parse_select()?);
            if self.into.is_some() {
                return Err(DovetailError::sql("0A000", "views must not contain SELECT INTO"));
            }
            let mut sql = self.text_since(start);
            if recursive {
                if self.peek_kw("WITH") {
                    return Err(DovetailError::sql("0A000", "WITH CHECK OPTION not supported on recursive views"));
                }
                // As the standard says, it is only another way to write this.
                let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
                let own = quoted(name.rsplit('.').next().unwrap_or(&name));
                let list = columns.iter().map(|c| quoted(c)).collect::<Vec<_>>().join(", ");
                sql = format!("WITH RECURSIVE {own}({list}) AS ({sql}) SELECT {list} FROM {own}");
                let Statement::Select(whole) = crate::parse_sql(&sql)? else { return Err(self.unexpected()) };
                *query = whole;
            }
            let mut check = None;
            if self.consume_kw("WITH") {
                check = Some(if self.consume_kw("LOCAL") { CheckOption::Local } else { CheckOption::Cascaded });
                if check == Some(CheckOption::Cascaded) {
                    self.consume_kw("CASCADED");
                }
                self.expect_kw("CHECK")?;
                self.expect_kw("OPTION")?;
            }
            return Ok(Statement::CreateView { name, or_replace, columns, query, sql, check });
        }
        if self.consume_kw("TRIGGER") {
            return self.parse_create_trigger();
        }
        if self.consume_kw("SEQUENCE") {
            let if_not_exists = self.parse_if_not_exists();
            let name = self.parse_qualified_name()?;
            let options = self.parse_sequence_options()?;
            return Ok(Statement::CreateSequence { name, if_not_exists, temporary, options });
        }
        if self.consume_kw("EXTENSION") {
            let if_not_exists = self.parse_if_not_exists();
            let name = self.expect_ident()?;
            self.consume_kw("WITH");
            let mut schema = None;
            loop {
                if self.consume_kw("SCHEMA") {
                    schema = Some(self.expect_ident()?);
                } else if self.consume_kw("VERSION") {
                    self.advance();
                } else if !self.consume_kw("CASCADE") {
                    break;
                }
            }
            return Ok(Statement::CreateExtension { name, if_not_exists, schema });
        }
        if self.consume_kw("SCHEMA") {
            let if_not_exists = self.parse_if_not_exists();
            let name = self.expect_ident()?;
            if self.consume_kw("AUTHORIZATION") {
                return Err(DovetailError::unsupported("AUTHORIZATION"));
            }
            return Ok(Statement::CreateSchema { name, if_not_exists });
        }
        if self.consume_kw("TYPE") {
            let name = self.parse_qualified_name()?;
            if !self.consume_kws(&["AS", "ENUM"]) {
                return Err(DovetailError::unsupported("CREATE TYPE other than AS ENUM"));
            }
            self.expect_token(Token::LParen)?;
            let labels = match self.peek() {
                Token::RParen => vec![],
                _ => self.comma_list(|p| p.parse_string())?,
            };
            self.expect_token(Token::RParen)?;
            return Ok(Statement::CreateType { name, labels });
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

    fn parse_string(&mut self) -> Result<String> {
        match self.advance() {
            Token::String(s) => Ok(s),
            _ => Err(self.unexpected_before()),
        }
    }

    /// After `ALTER TYPE`
    fn parse_alter_type(&mut self) -> Result<Statement> {
        let name = self.parse_qualified_name()?;
        let op = if self.consume_kws(&["ADD", "VALUE"]) {
            let if_not_exists = self.parse_if_not_exists();
            let label = self.parse_string()?;
            let near = match (self.consume_kw("BEFORE"), self.peek_kw("AFTER")) {
                (true, _) => Some((true, self.parse_string()?)),
                (_, true) => {
                    self.advance();
                    Some((false, self.parse_string()?))
                }
                _ => None,
            };
            AlterTypeOp::AddValue { label, if_not_exists, near }
        } else if self.consume_kws(&["RENAME", "VALUE"]) {
            let old = self.parse_string()?;
            self.expect_kw("TO")?;
            AlterTypeOp::RenameValue { old, new: self.parse_string()? }
        } else if self.consume_kws(&["RENAME", "TO"]) {
            AlterTypeOp::RenameTo(self.expect_ident()?)
        } else if self.consume_kws(&["SET", "SCHEMA"]) {
            AlterTypeOp::SetSchema(self.expect_ident()?)
        } else if self.consume_kws(&["OWNER", "TO"]) {
            AlterTypeOp::OwnerTo(self.parse_label()?)
        } else {
            return match self.peek() {
                Token::Ident(word) if ["ADD", "DROP", "ALTER", "RENAME", "SET"].iter().any(|w| w.eq_ignore_ascii_case(word)) => {
                    Err(DovetailError::unsupported("ALTER TYPE of a composite type"))
                }
                _ => Err(self.unexpected()),
            };
        };
        Ok(Statement::AlterType { name, op })
    }

    /// Options that ask for what every database is like anyway are accepted.
    fn parse_create_database(&mut self) -> Result<Statement> {
        let name = self.expect_ident()?;
        self.consume_kw("WITH");
        while !matches!(self.peek(), Token::Eof | Token::Semicolon) {
            let option = self.parse_label()?.to_ascii_uppercase();
            self.consume_token(&Token::Op("="));
            let value = match self.peek().clone() {
                Token::String(value) => {
                    self.advance();
                    value
                }
                _ => self.parse_label()?,
            };
            let is_usual = match option.as_str() {
                "OWNER" => true,
                "ENCODING" => ["UTF8", "UTF-8", "DEFAULT"].contains(&&value.to_ascii_uppercase()[..]),
                "TEMPLATE" => ["TEMPLATE0", "TEMPLATE1", "DEFAULT"].contains(&&value.to_ascii_uppercase()[..]),
                "LOCALE" | "LC_COLLATE" | "LC_CTYPE" => ["C", "POSIX"].contains(&&value.to_ascii_uppercase()[..]),
                _ => false,
            };
            if !is_usual {
                return Err(DovetailError::unsupported(format!("CREATE DATABASE .. {option} {value}")));
            }
        }
        Ok(Statement::CreateDatabase { name })
    }

    pub(super) fn parse_drop(&mut self) -> Result<Statement> {
        let what = self.parse_label()?.to_ascii_uppercase();
        if what == "DATABASE" {
            let if_exists = self.parse_if_exists();
            let name = self.expect_ident()?;
            if self.consume_kw("WITH") || self.peek() == &Token::LParen {
                // It waits for others in any case.
                self.expect_token(Token::LParen)?;
                self.expect_kw("FORCE")?;
                self.expect_token(Token::RParen)?;
            }
            return Ok(Statement::DropDatabase { name, if_exists });
        }
        if !matches!(what.as_str(), "TABLE" | "VIEW" | "MATERIALIZED" | "INDEX" | "TRIGGER" | "SEQUENCE" | "SCHEMA" | "EXTENSION" | "TYPE") {
            return Err(DovetailError::unsupported(format!("DROP {what}")));
        }
        if what == "INDEX" {
            self.consume_kw("CONCURRENTLY");
        }
        let materialized = what == "MATERIALIZED";
        if materialized {
            self.expect_kw("VIEW")?;
        }
        let if_exists = self.parse_if_exists();
        if what == "TRIGGER" {
            let name = self.expect_ident()?;
            let table = match self.consume_kw("ON") {
                true => Some(self.parse_qualified_name()?),
                false => None,
            };
            self.parse_cascade();
            return Ok(Statement::DropTrigger { name, table, if_exists });
        }
        let names = self.comma_list(|p| p.parse_qualified_name())?;
        let cascade = self.parse_cascade();
        Ok(match what.as_str() {
            "TABLE" => Statement::DropTable { names, if_exists, cascade },
            "VIEW" => Statement::DropView { names, if_exists, cascade },
            "MATERIALIZED" => Statement::DropMaterialized { names, if_exists, cascade },
            "SEQUENCE" => Statement::DropSequence { names, if_exists, cascade },
            "EXTENSION" => Statement::DropExtension { names, if_exists },
            "TYPE" => Statement::DropType { names, if_exists, cascade },
            "SCHEMA" => Statement::DropSchema { names, if_exists, cascade },
            _ => Statement::DropIndex { names, if_exists },
        })
    }

    fn parse_signed(&mut self) -> Result<i64> {
        let negative = self.consume_token(&Token::Op("-"));
        match self.advance() {
            Token::Number(n) => {
                let text = if negative { format!("-{n}") } else { n };
                text.parse().map_err(|_| DovetailError::sql("22003", format!("value \"{text}\" is out of range for type bigint")))
            }
            _ => Err(self.unexpected_before()),
        }
    }

    fn parse_sequence_options(&mut self) -> Result<SequenceOptions> {
        let mut options = SequenceOptions::default();
        loop {
            if self.consume_kw("AS") {
                options.ty = Some(self.parse_type()?);
            } else if self.consume_kw("INCREMENT") {
                self.consume_kw("BY");
                options.increment = Some(self.parse_signed()?);
            } else if self.consume_kw("START") {
                self.consume_kw("WITH");
                options.start = Some(self.parse_signed()?);
            } else if self.consume_kw("RESTART") {
                let with = self.consume_kw("WITH") || matches!(self.peek(), Token::Number(_) | Token::Op("-"));
                options.restart = Some(if with { Some(self.parse_signed()?) } else { None });
            } else if self.consume_kw("MINVALUE") {
                options.min = Some(Some(self.parse_signed()?));
            } else if self.consume_kw("MAXVALUE") {
                options.max = Some(Some(self.parse_signed()?));
            } else if self.consume_kws(&["NO", "MINVALUE"]) {
                options.min = Some(None);
            } else if self.consume_kws(&["NO", "MAXVALUE"]) {
                options.max = Some(None);
            } else if self.consume_kws(&["NO", "CYCLE"]) {
                options.cycle = Some(false);
            } else if self.consume_kw("CYCLE") {
                options.cycle = Some(true);
            } else if self.consume_kw("CACHE") {
                // How many values a session takes at once does not matter for what a sequence promises.
                if self.parse_signed()? < 1 {
                    return Err(DovetailError::sql("22023", "CACHE must be greater than zero"));
                }
            } else if self.consume_kws(&["OWNED", "BY"]) {
                if self.consume_kw("NONE") {
                    options.owner = Some(None);
                    continue;
                }
                let name = self.parse_qualified_name()?;
                let Some((table, column)) = name.rsplit_once('.') else {
                    return Err(DovetailError::sql("42601", "invalid OWNED BY option"));
                };
                options.owner = Some(Some((table.to_owned(), column.to_owned())));
            } else {
                return Ok(options);
            }
        }
    }

    /// `COMMENT ON .. IS 'text'`
    pub(super) fn parse_comment(&mut self) -> Result<Statement> {
        self.expect_kw("ON")?;
        let what = self.parse_label()?.to_ascii_uppercase();
        if what == "MATERIALIZED" {
            self.expect_kw("VIEW")?;
        }
        let target = match what.as_str() {
            "MATERIALIZED" | "TABLE" | "VIEW" | "INDEX" | "SEQUENCE" => CommentTarget::Relation(self.parse_qualified_name()?),
            "SCHEMA" => CommentTarget::Schema(self.expect_ident()?),
            "TYPE" => CommentTarget::Type(self.parse_qualified_name()?),
            "COLUMN" => {
                let name = self.parse_qualified_name()?;
                let Some((table, column)) = name.rsplit_once('.') else {
                    return Err(DovetailError::sql("42601", "column name must be qualified"));
                };
                CommentTarget::Column { table: table.to_owned(), column: column.to_owned() }
            }
            "CONSTRAINT" => {
                let name = self.expect_ident()?;
                self.expect_kw("ON")?;
                CommentTarget::Constraint { name, table: self.parse_qualified_name()? }
            }
            _ => return Err(DovetailError::unsupported(format!("COMMENT ON {what}"))),
        };
        self.expect_kw("IS")?;
        let text = match self.advance() {
            Token::String(text) => Some(text).filter(|t| !t.is_empty()),
            Token::Ident(word) if word.eq_ignore_ascii_case("null") => None,
            _ => return Err(self.unexpected_before()),
        };
        Ok(Statement::Comment { target, text })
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

    /// `[IF NOT EXISTS] name [(column, ..)] AS query [WITH [NO] DATA]`
    fn parse_create_materialized(&mut self) -> Result<Statement> {
        let if_not_exists = self.parse_if_not_exists();
        let name = self.parse_qualified_name()?;
        let mut stmt = CreateTableStmt { name, if_not_exists, ..CreateTableStmt::new() };
        if self.peek() == &Token::LParen {
            stmt.as_columns = self.parse_ident_list()?;
        }
        self.parse_table_options(&mut stmt)?;
        self.expect_kw("AS")?;
        let start = self.position();
        stmt.as_query = Some(Box::new(self.parse_select()?));
        if self.into.is_some() {
            return Err(DovetailError::sql("0A000", "materialized views must not contain SELECT INTO"));
        }
        stmt.materialized = Some(self.text_since(start));
        stmt.with_data = self.parse_with_data()?;
        Ok(Statement::CreateTable(stmt))
    }

    /// `[WITH [NO] DATA]`
    fn parse_with_data(&mut self) -> Result<bool> {
        let mut with_data = true;
        if self.consume_kw("WITH") {
            with_data = !self.consume_kw("NO");
            self.expect_kw("DATA")?;
        }
        Ok(with_data)
    }

    pub(super) fn parse_refresh(&mut self) -> Result<Statement> {
        self.expect_kw("MATERIALIZED")?;
        self.expect_kw("VIEW")?;
        let concurrently = self.consume_kw("CONCURRENTLY");
        let name = self.parse_qualified_name()?;
        let with_data = self.parse_with_data()?;
        if concurrently && !with_data {
            return Err(DovetailError::sql("42601", "CONCURRENTLY and WITH NO DATA options cannot be used together"));
        }
        Ok(Statement::Refresh { name, concurrently, with_data })
    }

    fn parse_create_table(&mut self, temporary: bool) -> Result<Statement> {
        let if_not_exists = self.parse_if_not_exists();
        let name = self.parse_qualified_name()?;
        let mut stmt = CreateTableStmt { name, if_not_exists, temporary, ..CreateTableStmt::new() };
        let names_only = matches!(self.peek_at(2), Token::Comma | Token::RParen);
        if self.peek() == &Token::LParen && names_only {
            let start = self.position();
            stmt.as_columns = self.parse_ident_list()?;
            self.parse_table_options(&mut stmt)?;
            if !self.peek_kw("AS") {
                self.rewind(start);
                stmt.as_columns.clear();
            }
        } else if self.peek() != &Token::LParen {
            self.parse_table_options(&mut stmt)?;
        }
        if self.consume_kw("AS") {
            stmt.as_query = Some(Box::new(self.parse_select()?));
            stmt.with_data = self.parse_with_data()?;
            return Ok(Statement::CreateTable(stmt));
        }
        self.expect_token(Token::LParen)?;
        if self.peek() != &Token::RParen {
            loop {
                let constraint = ["CONSTRAINT", "FOREIGN", "PRIMARY", "UNIQUE", "CHECK", "EXCLUDE"];
                if self.peek_kw("LIKE") {
                    let like = self.parse_like_clause(stmt.columns.len())?;
                    stmt.like.push(like);
                } else if constraint.iter().any(|kw| self.peek_kw(kw)) {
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
        self.parse_table_options(&mut stmt)?;
        Ok(Statement::CreateTable(stmt))
    }

    /// What follows the columns.
    fn parse_table_options(&mut self, stmt: &mut CreateTableStmt) -> Result<()> {
        for clause in ["INHERITS", "PARTITION"] {
            if self.peek_kw(clause) {
                return Err(DovetailError::unsupported(format!("CREATE TABLE .. {clause}")));
            }
        }
        if self.consume_kw("USING") {
            let method = self.expect_ident()?;
            if method != "heap" {
                return Err(DovetailError::sql("42704", format!("access method \"{method}\" does not exist")));
            }
        }
        if self.peek_kw("WITH") && self.peek_at(1) == &Token::LParen {
            self.advance();
            self.skip_storage_parameters()?;
        } else {
            self.consume_kws(&["WITHOUT", "OIDS"]);
        }
        if self.consume_kws(&["ON", "COMMIT"]) {
            if !stmt.temporary {
                return Err(DovetailError::sql("42P16", "ON COMMIT can only be used on temporary tables"));
            }
            stmt.drop_on_commit = self.consume_kw("DROP");
            if !stmt.drop_on_commit && !self.consume_kws(&["PRESERVE", "ROWS"]) {
                return Err(DovetailError::unsupported("ON COMMIT DELETE ROWS"));
            }
        }
        if self.consume_kw("TABLESPACE") {
            let space = self.expect_ident()?;
            if space != "pg_default" {
                return Err(DovetailError::sql("42704", format!("tablespace \"{space}\" does not exist")));
            }
        }
        Ok(())
    }

    /// `(fillfactor = 70, ..)`, which only changes how PostgreSQL stores rows.
    fn skip_storage_parameters(&mut self) -> Result<()> {
        self.expect_token(Token::LParen)?;
        while self.peek() != &Token::RParen {
            if self.advance() == Token::Eof {
                return Err(self.unexpected());
            }
        }
        self.expect_token(Token::RParen)
    }

    fn parse_like_clause(&mut self, at: usize) -> Result<LikeClause> {
        self.expect_kw("LIKE")?;
        let mut like = LikeClause { table: self.parse_qualified_name()?, at, ..Default::default() };
        loop {
            let on = self.consume_kw("INCLUDING");
            if !on && !self.consume_kw("EXCLUDING") {
                return Ok(like);
            }
            match self.parse_label()?.to_ascii_uppercase().as_str() {
                "ALL" => (like.defaults, like.generated, like.identity, like.constraints, like.indexes) = (on, on, on, on, on),
                "DEFAULTS" => like.defaults = on,
                "GENERATED" => like.generated = on,
                "IDENTITY" => like.identity = on,
                "CONSTRAINTS" => like.constraints = on,
                "INDEXES" => like.indexes = on,
                // Comments are not copied, and the others only change how PostgreSQL stores or plans.
                "COMMENTS" | "COMPRESSION" | "STATISTICS" | "STORAGE" => {}
                _ => return Err(self.unexpected_before()),
            }
        }
    }

    /// `[NOT] DEFERRABLE`, `INITIALLY ..`, `NOT VALID` and `NO INHERIT` after a constraint
    fn parse_constraint_flags(&mut self, kind: Option<&ConstraintKind>, of_column: bool) -> Result<ConstraintFlags> {
        let mut flags = ConstraintFlags::default();
        let mut deferrable = None;
        loop {
            if self.consume_kws(&["NOT", "DEFERRABLE"]) {
                deferrable = Some(false);
            } else if self.consume_kw("DEFERRABLE") {
                deferrable = Some(true);
            } else if self.consume_kws(&["INITIALLY", "DEFERRED"]) {
                flags.deferred = true;
            } else if self.consume_kws(&["INITIALLY", "IMMEDIATE"]) {
                flags.deferred = false;
            } else if !of_column && self.consume_kws(&["NOT", "VALID"]) {
                flags.not_valid = true;
            } else if matches!(kind, Some(ConstraintKind::Check(_))) && self.consume_kws(&["NO", "INHERIT"]) {
                flags.no_inherit = true;
            } else if self.consume_kws(&["NOT", "ENFORCED"]) {
                return Err(DovetailError::unsupported("NOT ENFORCED"));
            } else if !self.consume_kw("ENFORCED") {
                break;
            }
        }
        if flags.deferred && deferrable == Some(false) {
            return Err(DovetailError::syntax("constraint declared INITIALLY DEFERRED must be DEFERRABLE"));
        }
        flags.deferrable = flags.deferred || deferrable == Some(true);
        match kind {
            Some(ConstraintKind::Check(_)) if flags.deferrable && of_column => Err(DovetailError::syntax("misplaced DEFERRABLE clause")),
            Some(ConstraintKind::Check(_)) if flags.deferrable => {
                Err(DovetailError::sql("0A000", "CHECK constraints cannot be marked DEFERRABLE"))
            }
            Some(ConstraintKind::PrimaryKey(_) | ConstraintKind::Unique { .. }) if flags.not_valid => {
                Err(DovetailError::sql("0A000", "PRIMARY KEY and UNIQUE constraints cannot be marked NOT VALID"))
            }
            _ => Ok(flags),
        }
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
            identity: None,
            default: None,
            generated: None,
        };
        let mut not_null = None;
        loop {
            let constraint = match self.consume_kw("CONSTRAINT") {
                true => Some(self.expect_ident()?),
                false => None,
            };
            let mut add = |parser: &mut Self, kind| -> Result<()> {
                let flags = parser.parse_constraint_flags(Some(&kind), true)?;
                constraints.push(TableConstraint { name: constraint.clone(), kind, flags });
                Ok(())
            };
            if self.consume_kws(&["PRIMARY", "KEY"]) {
                let _ = self.consume_kw("ASC") || self.consume_kw("DESC");
                add(self, ConstraintKind::PrimaryKey(vec![name.clone()]))?;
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
                add(self, ConstraintKind::Unique { columns: vec![name.clone()], nulls_not_distinct })?;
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
                    let options = self.parse_identity_options()?;
                    if !column.ty.is_integer() {
                        let message = "identity column type must be smallint, integer, or bigint";
                        return Err(DovetailError::sql("22023", message));
                    }
                    column.auto_increment = true;
                    column.identity_always = always;
                    column.identity = Some(options);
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
                let check = self.parse_check()?;
                add(self, check)?;
            } else if self.consume_kw("REFERENCES") {
                let references = self.parse_references(vec![name.clone()])?;
                add(self, references)?;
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

    fn parse_identity_options(&mut self) -> Result<SequenceOptions> {
        if !self.consume_token(&Token::LParen) {
            return Ok(SequenceOptions::default());
        }
        let options = self.parse_sequence_options()?;
        self.expect_token(Token::RParen)?;
        Ok(options)
    }

    fn parse_nulls_distinct(&mut self) -> bool {
        self.consume_kws(&["NULLS", "DISTINCT"]);
        self.consume_kws(&["NULLS", "NOT", "DISTINCT"])
    }

    fn parse_check(&mut self) -> Result<ConstraintKind> {
        self.expect_token(Token::LParen)?;
        let check = self.parse_stored_expr()?;
        self.expect_token(Token::RParen)?;
        Ok(ConstraintKind::Check(check))
    }

    fn parse_table_constraint(&mut self) -> Result<TableConstraint> {
        let name = match self.consume_kw("CONSTRAINT") {
            true => Some(self.expect_ident()?),
            false => None,
        };
        let kind = if self.consume_kws(&["PRIMARY", "KEY"]) {
            ConstraintKind::PrimaryKey(self.parse_ident_list()?)
        } else if self.peek_kw("UNIQUE") && self.peek_kw_at(1, "USING") {
            return Err(DovetailError::unsupported("a constraint USING INDEX"));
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
        let flags = self.parse_constraint_flags(Some(&kind), false)?;
        Ok(TableConstraint { name, kind, flags })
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
        let (mut events, mut columns) = (vec![], vec![]);
        loop {
            let event = if self.consume_kw("INSERT") {
                TriggerEvent::Insert
            } else if self.consume_kw("UPDATE") {
                TriggerEvent::Update
            } else {
                self.expect_kw("DELETE")?;
                TriggerEvent::Delete
            };
            if events.contains(&event) {
                return Err(DovetailError::sql("42601", "duplicate trigger events specified"));
            }
            events.push(event);
            if event == TriggerEvent::Update && self.consume_kw("OF") {
                columns.push(self.expect_ident()?);
                while self.consume_token(&Token::Comma) {
                    columns.push(self.expect_ident()?);
                }
            }
            if !self.consume_kw("OR") {
                break;
            }
        }
        self.expect_kw("ON")?;
        let table_name = self.parse_qualified_name()?;
        if self.consume_kw("FOR") {
            self.consume_kw("EACH");
            self.expect_kw("ROW")?;
        }
        let mut condition = None;
        if self.consume_kw("WHEN") {
            let start = self.position();
            self.parse_expr()?;
            condition = Some(tokens_to_sql(&self.tokens[start..self.position()]).trim().to_owned());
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
        Ok(Statement::CreateTrigger(CreateTriggerStmt { name, if_not_exists, timing, events, columns, table_name, condition, body_sqls }))
    }

    pub(super) fn parse_alter(&mut self) -> Result<Statement> {
        for (word, kind) in [("INDEX", RelationKind::Index), ("VIEW", RelationKind::View), ("SEQUENCE", RelationKind::Sequence)] {
            if !self.consume_kw(word) {
                continue;
            }
            let if_exists = self.parse_if_exists();
            let name = self.parse_qualified_name()?;
            if self.consume_kws(&["RENAME", "TO"]) {
                return Ok(Statement::Rename { kind, name, if_exists, new_name: self.expect_ident()? });
            }
            if kind == RelationKind::Sequence {
                let options = self.parse_sequence_options()?;
                if options == SequenceOptions::default() {
                    return Err(self.unexpected());
                }
                return Ok(Statement::AlterSequence { name, if_exists, options });
            }
            return Err(DovetailError::unsupported(format!("ALTER {word} other than RENAME TO")));
        }
        if self.consume_kw("TYPE") {
            return self.parse_alter_type();
        }
        let materialized = self.consume_kws(&["MATERIALIZED", "VIEW"]);
        if !materialized && !self.consume_kw("TABLE") {
            return match self.peek().clone() {
                Token::Ident(what) => Err(DovetailError::unsupported(format!("ALTER {}", what.to_uppercase()))),
                _ => Err(self.unexpected()),
            };
        }
        let if_exists = self.parse_if_exists();
        if !materialized {
            self.consume_kw("ONLY");
        }
        let name = self.parse_qualified_name()?;
        let ops = self.comma_list(|p| p.parse_alter_table_op())?;
        if materialized {
            return Ok(Statement::AlterMaterialized { name, if_exists, ops });
        }
        Ok(Statement::AlterTable { name, if_exists, ops })
    }

    fn parse_alter_table_op(&mut self) -> Result<AlterTableOp> {
        if self.consume_kws(&["VALIDATE", "CONSTRAINT"]) {
            return self.expect_ident().map(AlterTableOp::ValidateConstraint);
        }
        if self.consume_kws(&["ALTER", "CONSTRAINT"]) {
            let name = self.expect_ident()?;
            return Ok(AlterTableOp::AlterConstraint { name, flags: self.parse_constraint_flags(None, true)? });
        }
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
                true => AlterTableOp::DropConstraint { name, if_exists, cascade },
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
            if self.consume_kws(&["DROP", "IDENTITY"]) {
                return Ok(AlterTableOp::DropIdentity { column, if_exists: self.parse_if_exists() });
            }
            if self.consume_kws(&["ADD", "GENERATED"]) {
                let always = self.parse_identity_kind()?;
                self.expect_kw("AS")?;
                self.expect_kw("IDENTITY")?;
                return Ok(AlterTableOp::AddIdentity { column, always, options: self.parse_identity_options()? });
            }
            if self.consume_kws(&["SET", "GENERATED"]) {
                let always = Some(self.parse_identity_kind()?);
                return Ok(AlterTableOp::SetIdentity { column, always, options: SequenceOptions::default() });
            }
            if self.peek_kw("RESTART") {
                return Ok(AlterTableOp::SetIdentity { column, always: None, options: self.parse_sequence_options()? });
            }
            if self.consume_kws(&["SET", "STATISTICS"]) {
                self.parse_signed()?;
                return Ok(AlterTableOp::Nothing { column: Some(column) });
            }
        }
        if self.consume_kws(&["OWNER", "TO"]) {
            return Ok(AlterTableOp::OwnerTo(self.parse_label()?));
        }
        if self.consume_kws(&["SET", "SCHEMA"]) {
            return Ok(AlterTableOp::SetSchema(self.expect_ident()?));
        }
        if self.consume_kws(&["REPLICA", "IDENTITY"]) {
            if !["FULL", "DEFAULT", "NOTHING"].iter().any(|kw| self.consume_kw(kw)) {
                return Err(DovetailError::unsupported("REPLICA IDENTITY USING INDEX"));
            }
            return Ok(AlterTableOp::Nothing { column: None });
        }
        if self.peek_kw("SET") && self.peek_at(1) == &Token::LParen {
            // Storage parameters.
            self.advance();
            self.skip_storage_parameters()?;
            return Ok(AlterTableOp::Nothing { column: None });
        }
        for (words, firing) in [
            (&["DISABLE", "TRIGGER"][..], TriggerFiring::Never),
            (&["ENABLE", "TRIGGER"], TriggerFiring::Usual),
            (&["ENABLE", "ALWAYS", "TRIGGER"], TriggerFiring::Always),
            (&["ENABLE", "REPLICA", "TRIGGER"], TriggerFiring::Replica),
        ] {
            if self.consume_kws(words) {
                let which = match words.len() {
                    2 if self.consume_kw("ALL") => TriggerChoice::All,
                    2 if self.consume_kw("USER") => TriggerChoice::User,
                    _ => TriggerChoice::Name(self.expect_ident()?),
                };
                return Ok(AlterTableOp::SetTrigger { which, firing });
            }
        }
        let word = match self.peek() {
            Token::Ident(word) => word.to_uppercase(),
            _ => return Err(self.unexpected()),
        };
        Err(DovetailError::unsupported(format!("ALTER TABLE .. {word}")))
    }

    /// Whether it is `ALWAYS` and not `BY DEFAULT`.
    fn parse_identity_kind(&mut self) -> Result<bool> {
        if self.consume_kw("ALWAYS") {
            return Ok(true);
        }
        self.expect_kw("BY")?;
        self.expect_kw("DEFAULT")?;
        Ok(false)
    }

    /// After `REINDEX`
    pub(super) fn parse_reindex(&mut self) -> Result<Statement> {
        if self.consume_token(&Token::LParen) {
            self.comma_list(|p| match p.consume_kw("VERBOSE") || p.consume_kw("CONCURRENTLY") {
                true => Ok(()),
                false => Err(p.unexpected()),
            })?;
            self.expect_token(Token::RParen)?;
        }
        for kind in ["SCHEMA", "DATABASE", "SYSTEM"] {
            if self.peek_kw(kind) {
                return Err(DovetailError::unsupported(format!("REINDEX {kind}")));
            }
        }
        let is_index = self.consume_kw("INDEX");
        if !is_index {
            self.expect_kw("TABLE")?;
        }
        // Others wait either way.
        self.consume_kw("CONCURRENTLY");
        Ok(Statement::Reindex { is_index, name: self.parse_qualified_name()? })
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
                "HASH" => IndexMethod::Hash,
                "FTS" | "FTS5" => IndexMethod::Fts,
                other => return Err(DovetailError::unsupported(format!("the index method {other}"))),
            },
        };
        let own_name = match method {
            IndexMethod::Gin => "gin",
            IndexMethod::Hash => "hash",
            _ => "fts",
        };
        let mut orders = vec![];
        self.expect_token(Token::LParen)?;
        let items = self.comma_list(|p| {
            // The parentheses around an expression are not those of a subquery, which needs its own.
            if p.peek() == &Token::LParen {
                if let Token::Ident(word) = p.peek_at(1) {
                    if ["SELECT", "VALUES", "WITH", "TABLE"].iter().any(|w| word.eq_ignore_ascii_case(w)) {
                        p.advance();
                        return Err(p.unexpected());
                    }
                }
            }
            let expr = p.parse_stored_expr()?;
            // Operator classes such as `text_pattern_ops` choose how to compare, which is one way here.
            if matches!(p.peek(), Token::Ident(s) if s.to_ascii_lowercase().ends_with("_ops")) {
                p.advance();
            }
            // Indexes can be read in both directions, so this is only part of the definition.
            let no_order = |what: &str| DovetailError::sql("0A000", format!("access method \"{own_name}\" does not support {what} options"));
            let desc = p.consume_kw("DESC");
            if (desc || p.consume_kw("ASC")) && method != IndexMethod::BTree {
                return Err(no_order("ASC/DESC"));
            }
            let first = p.consume_kws(&["NULLS", "FIRST"]);
            let last = !first && p.consume_kws(&["NULLS", "LAST"]);
            if (first || last) && method != IndexMethod::BTree {
                return Err(no_order("NULLS FIRST/LAST"));
            }
            orders.push(desc as u8 + 2 * (first || desc && !last) as u8);
            Ok(expr)
        })?;
        if orders.iter().all(|order| *order == 0) {
            orders.clear();
        }
        self.expect_token(Token::RParen)?;
        let include = if self.consume_kw("INCLUDE") {
            self.expect_token(Token::LParen)?;
            let names = self.comma_list(|p| match p.parse_expr()? {
                Expr::Column { name, .. } => Ok(name),
                _ => Err(DovetailError::sql("0A000", "expressions are not supported in included columns")),
            })?;
            self.expect_token(Token::RParen)?;
            names
        } else {
            vec![]
        };
        let nulls_not_distinct = self.parse_nulls_distinct();
        if self.consume_kw("WITH") {
            self.skip_storage_parameters()?;
        }
        if self.consume_kw("TABLESPACE") {
            let space = self.expect_ident()?;
            if space != "pg_default" {
                return Err(DovetailError::sql("42704", format!("tablespace \"{space}\" does not exist")));
            }
        }
        let path = if let [item] = &items[..] { json_path(&item.expr, BinaryOp::JsonArrowText) } else { None };
        let item = |item: StoredExpr| match item.expr {
            Expr::Column { name, .. } => IndexItem::Column(name),
            _ => IndexItem::Expression(item),
        };
        let target = match path {
            Some((column, path)) => IndexTarget::JsonPathExpr { column, path },
            None => IndexTarget::Items(items.into_iter().map(item).collect()),
        };
        let predicate = match self.consume_kw("WHERE") {
            true => Some(self.parse_stored_expr()?),
            false => None,
        };
        Ok(Statement::CreateIndex(CreateIndexStmt { name, if_not_exists, table_name, unique, method, nulls_not_distinct, target, orders, include, predicate }))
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

/// Whether a key of a JSON object can stand in a path like `$.a.b`.
pub fn is_path_key(key: &str) -> bool {
    !key.is_empty() && key.trim() == key && !key.contains(['.', '[', ']', '$', '"'])
}

/// The column and the path of `column -> 'a' ->> 'b'`, which is `$.a.b`.
fn json_path(e: &Expr, last: BinaryOp) -> Option<(String, String)> {
    let Expr::BinaryOp { left, op, right } = e else { return None };
    let Expr::Literal(Literal::String(key)) = &**right else { return None };
    if *op != last || !is_path_key(key) {
        return None;
    }
    let (column, path) = match &**left {
        Expr::Column { name, .. } => (name.clone(), "$".into()),
        inner => json_path(inner, BinaryOp::JsonArrow)?,
    };
    Some((column, format!("{path}.{key}")))
}
