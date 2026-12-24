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

pub fn parse_expr_sql(sql: &str) -> Result<Expr> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser { tokens, pos: 0 };
    let expr = parser.parse_expr()?;
    if parser.peek() != &Token::Eof {
        return Err(DovetailError::InvalidArgument(format!(
            "Unexpected trailing token {:?} in expression",
            parser.peek()
        )));
    }
    Ok(expr)
}

/// Renames a column in the SQL text of a constraint or index predicate.
pub fn rename_column_in_expr(sql: &str, old: &str, new: &str) -> Result<String> {
    let mut tokens = tokenize(sql)?;
    for i in 0..tokens.len() {
        let is_type = i > 0
            && match &tokens[i - 1] {
                Token::DoubleColon => true,
                Token::Ident(word) => word.eq_ignore_ascii_case("as"),
                _ => false,
            };
        // Not a function or the table in `table.column`.
        let is_column = !matches!(tokens.get(i + 1), Some(Token::LParen | Token::Dot)) && !is_type;
        if let Token::Ident(name) = &mut tokens[i] {
            if is_column && name.eq_ignore_ascii_case(old) {
                *name = new.to_owned();
            }
        }
    }
    Ok(tokens_to_sql(&tokens))
}

fn tokens_to_sql(tokens: &[Token]) -> String {
    let mut out = String::new();
    for (i, tok) in tokens.iter().enumerate() {
        let piece: String = match tok {
            Token::Ident(s)
                if s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && !s.starts_with(|c: char| c.is_ascii_digit()) =>
            {
                s.clone()
            }
            Token::Ident(s) => format!("\"{s}\""),
            Token::String(s) => format!("'{}'", s.replace('\'', "''")),
            Token::Int(n) => n.to_string(),
            Token::Float(f) => f.to_string(),
            Token::Param(n) => format!("${}", n),
            Token::LParen => "(".into(),
            Token::RParen => ")".into(),
            Token::LBracket => "[".into(),
            Token::RBracket => "]".into(),
            Token::Comma => ",".into(),
            Token::Dot => ".".into(),
            Token::Semicolon => ";".into(),
            Token::Eq => "=".into(),
            Token::Ne => "!=".into(),
            Token::Lt => "<".into(),
            Token::Le => "<=".into(),
            Token::Gt => ">".into(),
            Token::Ge => ">=".into(),
            Token::Plus => "+".into(),
            Token::Minus => "-".into(),
            Token::Star => "*".into(),
            Token::Slash => "/".into(),
            Token::Percent => "%".into(),
            Token::DoubleColon => "::".into(),
            Token::Arrow => "->".into(),
            Token::DoubleArrow => "->>".into(),
            Token::HashArrow => "#>".into(),
            Token::HashDoubleArrow => "#>>".into(),
            Token::HashMinus => "#-".into(),
            Token::Contains => "@>".into(),
            Token::ContainedBy => "<@".into(),
            Token::PathExists => "@?".into(),
            Token::PathMatch => "@@".into(),
            Token::Question => "?".into(),
            Token::QuestionPipe => "?|".into(),
            Token::QuestionAmp => "?&".into(),
            Token::Concat => "||".into(),
            Token::Tilde => "~".into(),
            Token::TildeStar => "~*".into(),
            Token::NotTilde => "!~".into(),
            Token::NotTildeStar => "!~*".into(),
            Token::Eof => continue,
        };
        if i > 0 {
            let prev = &tokens[i - 1];
            let no_space = matches!(
                (prev, tok),
                (_, Token::Dot)
                    | (Token::Dot, _)
                    | (_, Token::Comma)
                    | (_, Token::RParen)
                    | (Token::LParen, _)
                    | (_, Token::DoubleColon)
                    | (Token::DoubleColon, _)
                    | (_, Token::Semicolon)
            );
            if !no_space {
                out.push(' ');
            }
        }
        out.push_str(&piece);
    }
    out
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

    /// Parses an optionally schema-qualified table/view/index name.
    /// Strips default `public.` / `main.` schema qualifiers while preserving `pg_catalog.*` and `information_schema.*`.
    fn expect_table_name(&mut self) -> Result<String> {
        let name = self.expect_ident()?;
        if self.peek() == &Token::Dot {
            self.advance();
            let sub = self.expect_ident()?;
            if name.eq_ignore_ascii_case("public") || name.eq_ignore_ascii_case("main") {
                return Ok(sub);
            }
            return Ok(format!("{}.{}", name, sub));
        }
        Ok(name)
    }

    fn parse_statement(&mut self) -> Result<Statement> {
        if self.consume_kw("EXPLAIN") {
            let analyze = self.consume_kw("ANALYZE");
            let inner = self.parse_statement()?;
            return Ok(if analyze {
                Statement::ExplainAnalyze(Box::new(inner))
            } else {
                Statement::Explain(Box::new(inner))
            });
        }
        if self.consume_kw("SHOW") {
            if self.consume_kw("TABLES") {
                return Ok(Statement::Show(ShowKind::Tables));
            }
            if self.consume_kw("VIEWS") {
                return Ok(Statement::Show(ShowKind::Views));
            }
            if self.consume_kw("TRIGGERS") {
                return Ok(Statement::Show(ShowKind::Triggers));
            }
            if self.consume_kw("INDEXES") || self.consume_kw("INDEX") {
                let tbl = if self.consume_kw("FROM") || self.consume_kw("ON") {
                    Some(self.expect_ident()?)
                } else {
                    None
                };
                return Ok(Statement::Show(ShowKind::Indexes(tbl)));
            }
            return Err(DovetailError::InvalidArgument(
                "Expected TABLES, VIEWS, INDEXES, or TRIGGERS after SHOW".into(),
            ));
        }
        if self.consume_kw("DESCRIBE") || self.consume_kw("DESC") {
            let tbl = self.expect_ident()?;
            return Ok(Statement::DescribeTable(tbl));
        }
        if self.consume_kw("PRAGMA") {
            let name = self.expect_ident()?.to_ascii_lowercase();
            let arg = if self.peek() == &Token::LParen {
                self.advance();
                let a = match self.advance() {
                    Token::Ident(s) | Token::String(s) => s,
                    Token::Int(n) => n.to_string(),
                    other => {
                        return Err(DovetailError::InvalidArgument(format!(
                            "Expected argument in PRAGMA, got {:?}",
                            other
                        )));
                    }
                };
                self.expect_token(Token::RParen)?;
                Some(a)
            } else if self.peek() == &Token::Eq {
                self.advance();
                let a = match self.advance() {
                    Token::Ident(s) | Token::String(s) => s,
                    Token::Int(n) => n.to_string(),
                    other => {
                        return Err(DovetailError::InvalidArgument(format!(
                            "Expected value after PRAGMA =, got {:?}",
                            other
                        )));
                    }
                };
                Some(a)
            } else {
                None
            };
            return Ok(Statement::Pragma { name, arg });
        }
        if self.consume_kw("COPY") {
            return self.parse_copy();
        }
        if self.consume_kw("BEGIN") || (self.consume_kw("START") && self.expect_kw("TRANSACTION").is_ok()) {
            let _ = self.consume_kw("TRANSACTION")
                || self.consume_kw("WORK")
                || self.consume_kw("IMMEDIATE")
                || self.consume_kw("DEFERRED")
                || self.consume_kw("EXCLUSIVE");
            // Consume optional PostgreSQL transaction modes (ISOLATION LEVEL ..., READ WRITE / READ ONLY)
            loop {
                if self.consume_kw("ISOLATION") {
                    let _ = self.consume_kw("LEVEL");
                    if self.consume_kw("READ") {
                        let _ = self.consume_kw("COMMITTED") || self.consume_kw("UNCOMMITTED");
                    } else if self.consume_kw("REPEATABLE") {
                        let _ = self.consume_kw("READ");
                    } else {
                        let _ = self.consume_kw("SERIALIZABLE");
                    }
                    if self.peek() == &Token::Comma {
                        self.advance();
                    }
                    continue;
                }
                if self.consume_kw("READ") {
                    let _ = self.consume_kw("WRITE") || self.consume_kw("ONLY");
                    if self.peek() == &Token::Comma {
                        self.advance();
                    }
                    continue;
                }
                break;
            }
            return Ok(Statement::Begin);
        }
        if self.consume_kw("COMMIT") || self.consume_kw("END") {
            let _ = self.consume_kw("TRANSACTION") || self.consume_kw("WORK");
            return Ok(Statement::Commit);
        }
        if self.consume_kw("ROLLBACK") || self.consume_kw("ABORT") {
            let _ = self.consume_kw("TRANSACTION") || self.consume_kw("WORK");
            if self.consume_kw("TO") {
                let _ = self.consume_kw("SAVEPOINT");
                let sp = self.expect_ident()?;
                return Ok(Statement::RollbackToSavepoint(sp));
            }
            return Ok(Statement::Rollback);
        }
        if self.consume_kw("SAVEPOINT") {
            let sp = self.expect_ident()?;
            return Ok(Statement::Savepoint(sp));
        }
        if self.consume_kw("RELEASE") {
            let _ = self.consume_kw("SAVEPOINT");
            let sp = self.expect_ident()?;
            return Ok(Statement::ReleaseSavepoint(sp));
        }
        if self.consume_kw("CHECKPOINT") {
            return Ok(Statement::Checkpoint);
        }
        if self.consume_kw("VACUUM") {
            if self.consume_kw("INTO") {
                let target_expr = self.parse_expr()?;
                return Ok(Statement::VacuumInto(target_expr));
            }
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
            let or_replace = if self.consume_kw("OR") {
                self.expect_kw("REPLACE")?;
                true
            } else {
                false
            };
            let temporary = self.consume_kw("TEMP") || self.consume_kw("TEMPORARY");
            if self.consume_kw("VIEW") {
                let name = self.expect_table_name()?;
                self.expect_kw("AS")?;
                let query = Box::new(self.parse_select()?);
                return Ok(Statement::CreateView {
                    name,
                    or_replace,
                    query,
                });
            }
            if self.consume_kw("TABLE") {
                return self.parse_create_table(temporary);
            }
            if self.consume_kw("TRIGGER") {
                return self.parse_create_trigger();
            }
            if self.consume_kw("UNIQUE") {
                self.expect_kw("INDEX")?;
                return self.parse_create_index(true);
            }
            if self.consume_kw("INDEX") {
                return self.parse_create_index(false);
            }
            return Err(DovetailError::InvalidArgument(
                "Expected TABLE, VIEW, TRIGGER, or INDEX after CREATE".into(),
            ));
        }
        if self.consume_kw("ALTER") {
            return self.parse_alter_table();
        }
        if self.consume_kw("TRUNCATE") {
            let _ = self.consume_kw("TABLE");
            let name = self.expect_table_name()?;
            return Ok(Statement::TruncateTable { name });
        }
        if self.consume_kw("DROP") {
            if self.consume_kw("VIEW") {
                let if_exists = if self.consume_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                let name = self.expect_table_name()?;
                return Ok(Statement::DropView { name, if_exists });
            }
            if self.consume_kw("INDEX") {
                let if_exists = if self.consume_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                let name = self.expect_table_name()?;
                return Ok(Statement::DropIndex { name, if_exists });
            }
            if self.consume_kw("TRIGGER") {
                let if_exists = if self.consume_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                let name = self.expect_table_name()?;
                return Ok(Statement::DropTrigger { name, if_exists });
            }
            self.expect_kw("TABLE")?;
            let if_exists = if self.consume_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.expect_table_name()?;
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

    fn parse_copy(&mut self) -> Result<Statement> {
        let table_name = self.expect_table_name()?;
        let columns = if self.peek() == &Token::LParen {
            Some(self.parse_ident_paren_list()?)
        } else {
            None
        };
        let direction = if self.consume_kw("FROM") {
            CopyDirection::From
        } else if self.consume_kw("TO") {
            CopyDirection::To
        } else {
            return Err(DovetailError::InvalidArgument(
                "Expected FROM or TO in COPY statement".into(),
            ));
        };
        let path = match self.advance() {
            Token::String(s) => s,
            other => {
                return Err(DovetailError::InvalidArgument(format!(
                    "Expected file path string in COPY, got {:?}",
                    other
                )));
            }
        };
        let mut delimiter = ',';
        let mut header = false;
        let _ = self.consume_kw("WITH");
        if self.peek() == &Token::LParen {
            self.advance();
            while self.peek() != &Token::RParen && self.peek() != &Token::Eof {
                if self.consume_kw("FORMAT") {
                    let _ = self.expect_ident()?; // CSV
                } else if self.consume_kw("CSV") {
                    // ok
                } else if self.consume_kw("HEADER") {
                    if self.consume_kw("FALSE") {
                        header = false;
                    } else {
                        let _ = self.consume_kw("TRUE");
                        header = true;
                    }
                } else if self.consume_kw("DELIMITER") {
                    if let Token::String(s) = self.advance() {
                        if let Some(ch) = s.chars().next() {
                            delimiter = ch;
                        }
                    }
                } else {
                    self.advance();
                }
                let _ = self.peek() == &Token::Comma && {
                    self.advance();
                    true
                };
            }
            self.expect_token(Token::RParen)?;
        } else {
            loop {
                if self.consume_kw("CSV") {
                    continue;
                }
                if self.consume_kw("HEADER") {
                    header = true;
                    continue;
                }
                if self.consume_kw("DELIMITER") {
                    if let Token::String(s) = self.advance() {
                        if let Some(ch) = s.chars().next() {
                            delimiter = ch;
                        }
                    }
                    continue;
                }
                break;
            }
        }
        Ok(Statement::Copy(CopyStmt {
            table_name,
            columns,
            direction,
            path,
            delimiter,
            header,
        }))
    }

    fn parse_data_type(&mut self) -> Result<(DataType, bool, Option<(i32, i16)>)> {
        let mut raw = self.expect_ident()?;
        // Support schema-qualified PostgreSQL types such as `pg_catalog.int4` or `pg_catalog.regclass`
        if self.peek() == &Token::Dot {
            self.advance();
            raw = self.expect_ident()?;
        }
        // Handle `CHARACTER VARYING` / `DOUBLE PRECISION`
        if raw.eq_ignore_ascii_case("CHARACTER") {
            let _ = self.consume_kw("VARYING");
        } else if raw.eq_ignore_ascii_case("DOUBLE") {
            let _ = self.consume_kw("PRECISION");
        }
        if self.peek() == &Token::LParen {
            self.advance();
            while self.peek() != &Token::RParen && self.peek() != &Token::Eof {
                self.advance();
            }
            self.expect_token(Token::RParen)?;
        }
        // Handle `TIMESTAMP/TIME [WITH | WITHOUT] TIME ZONE`
        let mut with_time_zone = false;
        if (raw.eq_ignore_ascii_case("TIMESTAMP") || raw.eq_ignore_ascii_case("TIME"))
            && (self.peek_kw("WITH") || self.peek_kw("WITHOUT"))
        {
            with_time_zone = self.peek_kw("WITH");
            self.advance();
            let _ = self.consume_kw("TIME");
            let _ = self.consume_kw("ZONE");
        }
        let mut is_array = false;
        while self.peek() == &Token::LBracket && self.peek_next() == &Token::RBracket {
            self.advance();
            self.advance();
            is_array = true;
        }
        let upper = raw.to_ascii_uppercase();
        let narrow_pg_oid = match upper.as_str() {
            "SMALLINT" | "INT2" | "SMALLSERIAL" => Some((21i32, 2i16)),
            "INT" | "INTEGER" | "INT4" | "SERIAL" => Some((23i32, 4i16)),
            "REAL" | "FLOAT4" => Some((700i32, 4i16)),
            "OID" => Some((26i32, 4i16)),
            _ => None,
        };
        let (base_dt, is_serial) = match upper.as_str() {
            "SERIAL" | "BIGSERIAL" | "SMALLSERIAL" => (DataType::Int64, true),
            "INT" | "INTEGER" | "BIGINT" | "INT64" | "SMALLINT" | "INT2" | "INT4" | "INT8"
            | "OID" | "REGCLASS" | "REGTYPE" | "REGPROC" | "REGPROCEDURE" | "REGROLE"
            | "REGNAMESPACE" | "XID" | "CID" => (DataType::Int64, false),
            "FLOAT" | "DOUBLE" | "REAL" | "FLOAT4" | "FLOAT8" => {
                let _ = self.consume_kw("PRECISION");
                (DataType::Float64, false)
            }
            "NUMERIC" | "DECIMAL" => (DataType::Decimal, false),
            "BOOL" | "BOOLEAN" => (DataType::Bool, false),
            "TIMESTAMPTZ" => (DataType::TimestampTz, false),
            "TIMESTAMP" => (
                if with_time_zone {
                    DataType::TimestampTz
                } else {
                    DataType::Timestamp
                },
                false,
            ),
            "DATETIME" => (DataType::Timestamp, false),
            "DATE" => (DataType::Date, false),
            "TIME" | "TIMETZ" => (DataType::Time, false),
            "UUID" => (DataType::Uuid, false),
            "ARRAY" | "INT2VECTOR" | "OIDVECTOR" | "ANYARRAY" => (DataType::Array, false),
            "TEXT" | "VARCHAR" | "CHAR" | "CHARACTER" | "BPCHAR" | "STRING" | "NAME"
            | "ACLITEM" | "PG_NODE_TREE" | "TID" | "ANYELEMENT" | "RECORD" | "VOID" => {
                (DataType::Text, false)
            }
            "BLOB" | "BYTEA" | "BINARY" => (DataType::Blob, false),
            "JSON" | "JSONB" => (DataType::Jsonb, false),
            other => {
                return Err(DovetailError::InvalidSchema(format!(
                    "Unknown SQL data type '{}'",
                    other
                )));
            }
        };
        if is_array {
            Ok((DataType::Array, false, None))
        } else {
            Ok((base_dt, is_serial, narrow_pg_oid))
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

    fn parse_fk_action(&mut self) -> Result<ForeignKeyAction> {
        if self.consume_kw("CASCADE") {
            Ok(ForeignKeyAction::Cascade)
        } else if self.consume_kw("SET") {
            self.expect_kw("NULL")?;
            Ok(ForeignKeyAction::SetNull)
        } else if self.consume_kw("RESTRICT") || self.consume_kw("NO") {
            let _ = self.consume_kw("ACTION");
            Ok(ForeignKeyAction::Restrict)
        } else {
            Err(DovetailError::InvalidArgument(format!(
                "Expected CASCADE, SET NULL, RESTRICT, or NO ACTION, got {:?}",
                self.peek()
            )))
        }
    }

    fn parse_references_clause(&mut self) -> Result<SqlForeignKey> {
        let ref_table = self.expect_ident()?;
        self.expect_token(Token::LParen)?;
        let ref_column = self.expect_ident()?;
        self.expect_token(Token::RParen)?;
        let mut on_delete = ForeignKeyAction::Restrict;
        let mut on_update = ForeignKeyAction::Restrict;
        while self.consume_kw("ON") {
            if self.consume_kw("DELETE") {
                on_delete = self.parse_fk_action()?;
            } else if self.consume_kw("UPDATE") {
                on_update = self.parse_fk_action()?;
            } else {
                return Err(DovetailError::InvalidArgument(format!(
                    "Expected DELETE or UPDATE after ON in REFERENCES, got {:?}",
                    self.peek()
                )));
            }
        }
        Ok(SqlForeignKey {
            ref_table,
            ref_column,
            on_delete,
            on_update,
        })
    }

    fn parse_check_expr_sql(&mut self) -> Result<String> {
        self.expect_token(Token::LParen)?;
        let start = self.pos;
        let _ = self.parse_expr()?;
        let end = self.pos;
        self.expect_token(Token::RParen)?;
        Ok(tokens_to_sql(&self.tokens[start..end]))
    }

    fn parse_column_def(&mut self, checks_out: &mut Vec<String>) -> Result<SqlColumnDef> {
        let col_name = self.expect_ident()?;
        let (data_type, is_serial, pg_type_oid) = self.parse_data_type()?;
        let mut nullable = !is_serial;
        let mut primary_key = false;
        let mut unique = false;
        let mut auto_increment = is_serial;
        let mut default_val = None;
        let mut foreign_key = None;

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
            } else if self.consume_kw("CHECK") {
                checks_out.push(self.parse_check_expr_sql()?);
            } else if self.consume_kw("REFERENCES") {
                foreign_key = Some(self.parse_references_clause()?);
            } else {
                break;
            }
        }
        Ok(SqlColumnDef {
            name: col_name,
            data_type,
            pg_type_oid,
            nullable,
            primary_key,
            unique,
            auto_increment,
            default_val,
            foreign_key,
        })
    }

    fn parse_ident_paren_list(&mut self) -> Result<Vec<String>> {
        self.expect_token(Token::LParen)?;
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
        Ok(cols)
    }

    fn parse_create_table(&mut self, temporary: bool) -> Result<Statement> {
        let if_not_exists = if self.consume_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.expect_table_name()?;

        // CTAS: `CREATE [TEMP] TABLE [IF NOT EXISTS] name AS SELECT ...`
        if self.consume_kw("AS") {
            let query = Box::new(self.parse_select()?);
            return Ok(Statement::CreateTable(CreateTableStmt {
                name,
                if_not_exists,
                temporary,
                columns: Vec::new(),
                primary_key_cols: Vec::new(),
                unique_groups: Vec::new(),
                checks: Vec::new(),
                as_query: Some(query),
            }));
        }

        self.expect_token(Token::LParen)?;

        let mut columns: Vec<SqlColumnDef> = Vec::new();
        let mut primary_key_cols: Vec<String> = Vec::new();
        let mut unique_groups: Vec<Vec<String>> = Vec::new();
        let mut checks: Vec<String> = Vec::new();
        loop {
            // Optional table-level constraint: [CONSTRAINT name] FOREIGN KEY / PRIMARY KEY / UNIQUE / CHECK
            let _ = if self.consume_kw("CONSTRAINT") {
                Some(self.expect_ident()?)
            } else {
                None
            };
            if self.consume_kw("FOREIGN") {
                self.expect_kw("KEY")?;
                self.expect_token(Token::LParen)?;
                let fk_col = self.expect_ident()?;
                self.expect_token(Token::RParen)?;
                self.expect_kw("REFERENCES")?;
                let fk = self.parse_references_clause()?;
                let target = columns
                    .iter_mut()
                    .find(|c| c.name.eq_ignore_ascii_case(&fk_col))
                    .ok_or_else(|| {
                        DovetailError::InvalidSchema(format!(
                            "FOREIGN KEY column '{}' not found in table '{}'",
                            fk_col, name
                        ))
                    })?;
                target.foreign_key = Some(fk);
            } else if self.consume_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                let pk_cols = self.parse_ident_paren_list()?;
                if pk_cols.len() == 1 {
                    if let Some(target) = columns
                        .iter_mut()
                        .find(|c| c.name.eq_ignore_ascii_case(&pk_cols[0]))
                    {
                        target.primary_key = true;
                        target.nullable = false;
                    }
                } else {
                    for p in &pk_cols {
                        if let Some(target) =
                            columns.iter_mut().find(|c| c.name.eq_ignore_ascii_case(p))
                        {
                            target.nullable = false;
                        }
                    }
                }
                primary_key_cols = pk_cols;
            } else if self.consume_kw("UNIQUE") {
                let uq_cols = self.parse_ident_paren_list()?;
                if uq_cols.len() == 1 {
                    if let Some(target) = columns
                        .iter_mut()
                        .find(|c| c.name.eq_ignore_ascii_case(&uq_cols[0]))
                    {
                        target.unique = true;
                    }
                } else if uq_cols.len() > 1 {
                    unique_groups.push(uq_cols);
                }
            } else if self.consume_kw("CHECK") {
                checks.push(self.parse_check_expr_sql()?);
            } else {
                columns.push(self.parse_column_def(&mut checks)?);
            }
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
            temporary,
            columns,
            primary_key_cols,
            unique_groups,
            checks,
            as_query: None,
        }))
    }

    fn parse_create_trigger(&mut self) -> Result<Statement> {
        let if_not_exists = if self.consume_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.expect_ident()?;
        let timing = if self.consume_kw("BEFORE") {
            TriggerTiming::Before
        } else if self.consume_kw("AFTER") {
            TriggerTiming::After
        } else {
            return Err(DovetailError::InvalidArgument(
                "Expected BEFORE or AFTER in CREATE TRIGGER".into(),
            ));
        };
        let event = if self.consume_kw("INSERT") {
            TriggerEvent::Insert
        } else if self.consume_kw("UPDATE") {
            TriggerEvent::Update
        } else if self.consume_kw("DELETE") {
            TriggerEvent::Delete
        } else {
            return Err(DovetailError::InvalidArgument(
                "Expected INSERT, UPDATE, or DELETE in CREATE TRIGGER".into(),
            ));
        };
        self.expect_kw("ON")?;
        let table_name = self.expect_ident()?;
        if self.consume_kw("FOR") {
            self.expect_kw("EACH")?;
            self.expect_kw("ROW")?;
        }
        self.expect_kw("BEGIN")?;

        let mut body_sqls = Vec::new();
        let mut cur_start = self.pos;
        let mut case_depth = 0usize;
        while self.peek() != &Token::Eof {
            if self.peek_kw("CASE") {
                case_depth += 1;
                self.advance();
                continue;
            }
            if self.peek_kw("END") {
                if case_depth > 0 {
                    case_depth -= 1;
                    self.advance();
                    continue;
                }
                if cur_start < self.pos {
                    let s = tokens_to_sql(&self.tokens[cur_start..self.pos]);
                    if !s.trim().is_empty() {
                        body_sqls.push(s);
                    }
                }
                self.advance(); // consume END
                return Ok(Statement::CreateTrigger(CreateTriggerStmt {
                    name,
                    if_not_exists,
                    timing,
                    event,
                    table_name,
                    body_sqls,
                }));
            }
            if self.peek() == &Token::Semicolon {
                if cur_start < self.pos {
                    let s = tokens_to_sql(&self.tokens[cur_start..self.pos]);
                    if !s.trim().is_empty() {
                        body_sqls.push(s);
                    }
                }
                self.advance();
                cur_start = self.pos;
                continue;
            }
            self.advance();
        }
        Err(DovetailError::InvalidArgument(
            "Unterminated CREATE TRIGGER body (missing END)".into(),
        ))
    }

    fn parse_alter_table(&mut self) -> Result<Statement> {
        self.expect_kw("TABLE")?;
        let name = self.expect_table_name()?;
        if self.consume_kw("ADD") {
            let _ = self.consume_kw("COLUMN");
            let mut unused_checks = Vec::new();
            let col = self.parse_column_def(&mut unused_checks)?;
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
        } else if self.consume_kw("RENAME") {
            if self.consume_kw("TO") {
                let new_name = self.expect_ident()?;
                Ok(Statement::AlterTable {
                    name,
                    op: AlterTableOp::RenameTable(new_name),
                })
            } else {
                let _ = self.consume_kw("COLUMN");
                let old_name = self.expect_ident()?;
                self.expect_kw("TO")?;
                let new_name = self.expect_ident()?;
                Ok(Statement::AlterTable {
                    name,
                    op: AlterTableOp::RenameColumn { old_name, new_name },
                })
            }
        } else {
            Err(DovetailError::InvalidArgument(
                "Expected ADD COLUMN, DROP COLUMN, RENAME TO, or RENAME COLUMN after ALTER TABLE"
                    .into(),
            ))
        }
    }

    fn parse_create_index(&mut self, unique: bool) -> Result<Statement> {
        let _ = if self.consume_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.expect_table_name()?;
        self.expect_kw("ON")?;
        let table_name = self.expect_table_name()?;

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
                Expr::Column { name, .. } => {
                    if self.peek() == &Token::Comma {
                        let mut cols = vec![name];
                        while self.peek() == &Token::Comma {
                            self.advance();
                            cols.push(self.expect_ident()?);
                        }
                        IndexTarget::Columns(cols)
                    } else {
                        IndexTarget::Column(name)
                    }
                }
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

        // Optional Partial Index predicate: `WHERE <expr>`
        let (predicate_sql, predicate) = if self.consume_kw("WHERE") {
            let start = self.pos;
            let expr = self.parse_expr()?;
            let end = self.pos;
            (Some(tokens_to_sql(&self.tokens[start..end])), Some(expr))
        } else {
            (None, None)
        };

        Ok(Statement::CreateIndex(CreateIndexStmt {
            name,
            table_name,
            unique,
            method,
            target,
            predicate_sql,
            predicate,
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
        let table_name = self.expect_table_name()?;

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

        let source = if self.peek_kw("SELECT") || self.peek_kw("WITH") {
            InsertSource::Query(Box::new(self.parse_select()?))
        } else {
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
            InsertSource::Values(values)
        };

        let on_conflict = if self.consume_kw("ON") {
            self.expect_kw("CONFLICT")?;
            let mut target_columns = Vec::new();
            if self.peek() == &Token::LParen {
                self.advance();
                loop {
                    target_columns.push(self.expect_ident()?);
                    if self.peek() == &Token::Comma {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect_token(Token::RParen)?;
            }
            self.expect_kw("DO")?;
            let action = if self.consume_kw("NOTHING") {
                OnConflictAction::DoNothing
            } else {
                self.expect_kw("UPDATE")?;
                self.expect_kw("SET")?;
                let mut assigns = Vec::new();
                loop {
                    let col = self.expect_ident()?;
                    self.expect_token(Token::Eq)?;
                    let expr = self.parse_expr()?;
                    assigns.push((col, expr));
                    if self.peek() == &Token::Comma {
                        self.advance();
                    } else {
                        break;
                    }
                }
                OnConflictAction::DoUpdate(assigns)
            };
            Some(OnConflictClause {
                target_columns,
                action,
            })
        } else {
            None
        };

        let returning = if self.consume_kw("RETURNING") {
            Some(self.parse_select_item_list()?)
        } else {
            None
        };

        Ok(Statement::Insert(InsertStmt {
            table_name,
            columns,
            source,
            or_replace,
            on_conflict,
            returning,
        }))
    }

    fn parse_update(&mut self) -> Result<Statement> {
        let table_name = self.expect_table_name()?;
        let alias = if self.consume_kw("AS") {
            Some(self.expect_ident()?)
        } else if matches!(self.peek(), Token::Ident(s) if !s.eq_ignore_ascii_case("SET")) {
            Some(self.expect_ident()?)
        } else {
            None
        };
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
        let (from, joins) = if self.consume_kw("FROM") {
            let f = self.parse_table_factor()?;
            let j = self.parse_joins()?;
            (Some(f), j)
        } else {
            (None, Vec::new())
        };
        let where_clause = if self.consume_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.consume_kw("RETURNING") {
            Some(self.parse_select_item_list()?)
        } else {
            None
        };
        Ok(Statement::Update(UpdateStmt {
            table_name,
            alias,
            assignments,
            from,
            joins,
            where_clause,
            returning,
        }))
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_kw("FROM")?;
        let table_name = self.expect_table_name()?;
        let alias = if self.consume_kw("AS") {
            Some(self.expect_ident()?)
        } else if matches!(self.peek(), Token::Ident(s) if !is_table_alias_boundary(s)) {
            Some(self.expect_ident()?)
        } else {
            None
        };
        let (using, joins) = if self.consume_kw("USING") {
            let u = self.parse_table_factor()?;
            let j = self.parse_joins()?;
            (Some(u), j)
        } else {
            (None, Vec::new())
        };
        let where_clause = if self.consume_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.consume_kw("RETURNING") {
            Some(self.parse_select_item_list()?)
        } else {
            None
        };
        Ok(Statement::Delete(DeleteStmt {
            table_name,
            alias,
            using,
            joins,
            where_clause,
            returning,
        }))
    }

    fn parse_select_item_list(&mut self) -> Result<Vec<SelectItem>> {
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
        Ok(projection)
    }

    fn parse_select(&mut self) -> Result<SelectStmt> {
        // Optional CTEs: `WITH [RECURSIVE] name [(c1, c2)] AS (SELECT ...), ...`
        let mut ctes = Vec::new();
        if self.consume_kw("WITH") {
            let recursive = self.consume_kw("RECURSIVE");
            loop {
                let name = self.expect_ident()?;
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
                self.expect_kw("AS")?;
                self.expect_token(Token::LParen)?;
                let query = self.parse_select()?;
                self.expect_token(Token::RParen)?;
                ctes.push(CteDef {
                    name,
                    columns,
                    query,
                    recursive,
                });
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

    fn parse_joins(&mut self) -> Result<Vec<JoinClause>> {
        let mut joins = Vec::new();
        loop {
            let natural = self.consume_kw("NATURAL");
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
            } else if self.consume_kw("FULL") {
                let _ = self.consume_kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinType::Full
            } else if self.consume_kw("CROSS") {
                self.expect_kw("JOIN")?;
                JoinType::Cross
            } else if self.consume_kw("JOIN") {
                JoinType::Inner
            } else if !natural && self.peek() == &Token::Comma {
                self.advance();
                JoinType::Cross
            } else if natural {
                return Err(DovetailError::InvalidArgument(
                    "Expected JOIN after NATURAL".into(),
                ));
            } else {
                break;
            };

            let right = self.parse_table_factor()?;
            let mut on = None;
            let mut using_cols = Vec::new();
            if self.consume_kw("ON") {
                on = Some(self.parse_expr()?);
            } else if self.consume_kw("USING") {
                using_cols = self.parse_ident_paren_list()?;
            }
            joins.push(JoinClause {
                join_type,
                natural,
                right,
                on,
                using_cols,
            });
        }
        Ok(joins)
    }

    fn parse_group_by_clause(&mut self) -> Result<(Vec<Expr>, Option<Vec<Vec<Expr>>>)> {
        let mut item_sets: Vec<Vec<Vec<Expr>>> = Vec::new();
        let mut has_extended = false;

        loop {
            if self.consume_kw("ROLLUP") {
                has_extended = true;
                self.expect_token(Token::LParen)?;
                let mut exprs = Vec::new();
                if self.peek() != &Token::RParen {
                    loop {
                        exprs.push(self.parse_expr()?);
                        if self.peek() == &Token::Comma {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                }
                self.expect_token(Token::RParen)?;
                let mut sets = Vec::with_capacity(exprs.len() + 1);
                for len in (0..=exprs.len()).rev() {
                    sets.push(exprs[..len].to_vec());
                }
                item_sets.push(sets);
            } else if self.consume_kw("CUBE") {
                has_extended = true;
                self.expect_token(Token::LParen)?;
                let mut exprs = Vec::new();
                if self.peek() != &Token::RParen {
                    loop {
                        exprs.push(self.parse_expr()?);
                        if self.peek() == &Token::Comma {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                }
                self.expect_token(Token::RParen)?;
                let n = exprs.len();
                let mut sets = Vec::with_capacity(1usize << n.min(10));
                for mask in (0..(1usize << n.min(10))).rev() {
                    let mut subset = Vec::new();
                    for (bit, e) in exprs.iter().enumerate() {
                        if (mask & (1 << (n - 1 - bit))) != 0 {
                            subset.push(e.clone());
                        }
                    }
                    sets.push(subset);
                }
                item_sets.push(sets);
            } else if self.consume_kw("GROUPING") {
                self.expect_kw("SETS")?;
                has_extended = true;
                self.expect_token(Token::LParen)?;
                let mut sets = Vec::new();
                loop {
                    if self.peek() == &Token::LParen {
                        self.advance();
                        let mut subset = Vec::new();
                        if self.peek() != &Token::RParen {
                            loop {
                                subset.push(self.parse_expr()?);
                                if self.peek() == &Token::Comma {
                                    self.advance();
                                } else {
                                    break;
                                }
                            }
                        }
                        self.expect_token(Token::RParen)?;
                        sets.push(subset);
                    } else {
                        sets.push(vec![self.parse_expr()?]);
                    }
                    if self.peek() == &Token::Comma {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect_token(Token::RParen)?;
                item_sets.push(sets);
            } else {
                let e = self.parse_expr()?;
                item_sets.push(vec![vec![e]]);
            }

            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }

        // Cartesian product across group-by items
        let mut combined: Vec<Vec<Expr>> = vec![Vec::new()];
        for sets in item_sets {
            let mut next = Vec::with_capacity(combined.len() * sets.len());
            for prefix in &combined {
                for s in &sets {
                    let mut row = prefix.clone();
                    row.extend(s.iter().cloned());
                    next.push(row);
                }
            }
            combined = next;
        }

        let mut all_exprs: Vec<Expr> = Vec::new();
        for set in &combined {
            for e in set {
                if !all_exprs.contains(e) {
                    all_exprs.push(e.clone());
                }
            }
        }

        if has_extended {
            Ok((all_exprs, Some(combined)))
        } else {
            Ok((combined.into_iter().next().unwrap_or_default(), None))
        }
    }

    fn parse_select_core(&mut self) -> Result<SelectStmt> {
        self.expect_kw("SELECT")?;
        let mut distinct = false;
        let mut distinct_on = Vec::new();
        if self.consume_kw("DISTINCT") {
            if self.consume_kw("ON") {
                self.expect_token(Token::LParen)?;
                loop {
                    distinct_on.push(self.parse_expr()?);
                    if self.peek() == &Token::Comma {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect_token(Token::RParen)?;
            } else {
                distinct = true;
            }
        }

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
            joins = self.parse_joins()?;
        }

        // WHERE
        let where_clause = if self.consume_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        // GROUP BY (plain, ROLLUP, CUBE, GROUPING SETS)
        let (group_by, grouping_sets) = if self.consume_kw("GROUP") {
            self.expect_kw("BY")?;
            self.parse_group_by_clause()?
        } else {
            (Vec::new(), None)
        };

        // HAVING
        let having = if self.consume_kw("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        Ok(SelectStmt {
            ctes: Vec::new(),
            distinct,
            distinct_on,
            projection,
            from,
            joins,
            where_clause,
            group_by,
            grouping_sets,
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
            let nulls_first = if self.consume_kw("NULLS") {
                if self.consume_kw("FIRST") {
                    Some(true)
                } else if self.consume_kw("LAST") {
                    Some(false)
                } else {
                    return Err(DovetailError::InvalidArgument(
                        "Expected FIRST or LAST after NULLS in ORDER BY".into(),
                    ));
                }
            } else {
                None
            };
            order_by.push(OrderByExpr {
                expr,
                desc,
                nulls_first,
            });
            if self.peek() == &Token::Comma {
                self.advance();
            } else {
                break;
            }
        }
        Ok(order_by)
    }

    fn parse_window_frame_bound(&mut self) -> Result<WindowFrameBound> {
        if self.consume_kw("UNBOUNDED") {
            if self.consume_kw("PRECEDING") {
                return Ok(WindowFrameBound::UnboundedPreceding);
            }
            if self.consume_kw("FOLLOWING") {
                return Ok(WindowFrameBound::UnboundedFollowing);
            }
            return Err(DovetailError::InvalidArgument(
                "Expected PRECEDING or FOLLOWING after UNBOUNDED".into(),
            ));
        }
        if self.consume_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(WindowFrameBound::CurrentRow);
        }
        let n = self.parse_usize_literal("window frame bound")?;
        if self.consume_kw("PRECEDING") {
            Ok(WindowFrameBound::Preceding(n))
        } else if self.consume_kw("FOLLOWING") {
            Ok(WindowFrameBound::Following(n))
        } else {
            Err(DovetailError::InvalidArgument(
                "Expected PRECEDING or FOLLOWING after window frame offset".into(),
            ))
        }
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

        let name = self.expect_table_name()?;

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
                Token::Tilde => BinaryOp::RegexMatch,
                Token::TildeStar => BinaryOp::RegexIMatch,
                Token::NotTilde => BinaryOp::RegexNotMatch,
                Token::NotTildeStar => BinaryOp::RegexNotIMatch,
                _ => break,
            };
            self.advance();
            if (self.peek_kw("ANY") || self.peek_kw("SOME") || self.peek_kw("ALL"))
                && self.peek_next() == &Token::LParen
            {
                lhs = self.parse_quantified(lhs, op)?;
                continue;
            }
            let rhs = self.parse_concat()?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    /// `ANY(...)`, `SOME(...)` or `ALL(...)` after `lhs op`.
    fn parse_quantified(&mut self, lhs: Expr, op: BinaryOp) -> Result<Expr> {
        let all = self.peek_kw("ALL");
        self.advance();
        self.expect_token(Token::LParen)?;
        // `= ANY` is `IN`, and `<> ALL` is `NOT IN`.
        let list = match (op, all) {
            (BinaryOp::Eq, false) => Some(false),
            (BinaryOp::Ne, true) => Some(true),
            _ => None,
        };
        if self.peek_kw("SELECT") || self.peek_kw("WITH") {
            let Some(negated) = list else {
                return Err(DovetailError::InvalidArgument(
                    "Only = ANY and <> ALL are supported with a subquery".into(),
                ));
            };
            let subquery = Box::new(self.parse_select()?);
            self.expect_token(Token::RParen)?;
            return Ok(Expr::InSubquery { expr: Box::new(lhs), subquery, negated });
        }
        let array = self.parse_expr()?;
        self.expect_token(Token::RParen)?;
        let Some(op_name) = quantified_op_name(op) else {
            return Err(DovetailError::InvalidArgument(
                "ANY and ALL need one of the operators = <> < <= > >=".into(),
            ));
        };
        match array {
            Expr::Function { name, args, .. } if name == "__array" => {
                if let (Some(negated), false) = (list, args.is_empty()) {
                    return Ok(Expr::InList { expr: Box::new(lhs), list: args, negated });
                }
                let join = if all { BinaryOp::And } else { BinaryOp::Or };
                let compared = args.into_iter().map(|item| Expr::BinaryOp {
                    left: Box::new(lhs.clone()),
                    op,
                    right: Box::new(item),
                });
                Ok(compared
                    .reduce(|a, b| Expr::BinaryOp { left: Box::new(a), op: join, right: Box::new(b) })
                    .unwrap_or(Expr::Literal(Literal::Bool(all))))
            }
            array => Ok(function(
                "__quantified",
                vec![
                    lhs,
                    array,
                    Expr::Literal(Literal::String(op_name.into())),
                    Expr::Literal(Literal::Bool(all)),
                ],
            )),
        }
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
            lhs = match (is_interval(&lhs), is_interval(&rhs)) {
                (false, true) => add_interval(lhs, &rhs, op == BinaryOp::Sub),
                (true, false) if op == BinaryOp::Add => add_interval(rhs, &lhs, false),
                _ => Expr::BinaryOp {
                    left: Box::new(lhs),
                    op,
                    right: Box::new(rhs),
                },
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
        loop {
            if self.peek() == &Token::LBracket {
                self.advance();
                let idx_expr = self.parse_expr()?;
                self.expect_token(Token::RBracket)?;
                expr = Expr::Function {
                    name: "__array_get".into(),
                    args: vec![expr, idx_expr],
                    distinct: false,
                    filter: None,
                    over: None,
                };
            } else if self.peek() == &Token::DoubleColon {
                self.advance();
                let (dt, _, _) = self.parse_data_type()?;
                expr = Expr::Cast {
                    expr: Box::new(expr),
                    data_type: dt,
                };
            } else {
                break;
            }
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
        if self.consume_kw("CURRENT_TIMESTAMP") {
            return Ok(Expr::Function {
                name: "now".into(),
                args: Vec::new(),
                distinct: false,
                filter: None,
                over: None,
            });
        }
        if self.consume_kw("CURRENT_DATE") {
            return Ok(Expr::Function {
                name: "current_date".into(),
                args: Vec::new(),
                distinct: false,
                filter: None,
                over: None,
            });
        }
        if self.consume_kw("CURRENT_USER") {
            return Ok(Expr::Function {
                name: "current_user".into(),
                args: Vec::new(),
                distinct: false,
                filter: None,
                over: None,
            });
        }
        if self.consume_kw("SESSION_USER") {
            return Ok(Expr::Function {
                name: "session_user".into(),
                args: Vec::new(),
                distinct: false,
                filter: None,
                over: None,
            });
        }
        if self.peek_kw("CURRENT_SCHEMA") && self.peek_next() != &Token::LParen {
            self.advance();
            return Ok(Expr::Function {
                name: "current_schema".into(),
                args: Vec::new(),
                distinct: false,
                filter: None,
                over: None,
            });
        }
        if self.consume_kw("INTERVAL") {
            let spec = match self.advance() {
                Token::String(s) => s,
                other => {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Expected string literal after INTERVAL, got {:?}",
                        other
                    )));
                }
            };
            return Ok(Expr::Function {
                name: "__interval".into(),
                args: vec![Expr::Literal(Literal::String(spec))],
                distinct: false,
                filter: None,
                over: None,
            });
        }
        if self.consume_kw("EXTRACT") {
            self.expect_token(Token::LParen)?;
            let field = self.expect_ident()?.to_ascii_lowercase();
            self.expect_kw("FROM")?;
            let src = self.parse_expr()?;
            self.expect_token(Token::RParen)?;
            return Ok(Expr::Function {
                name: "extract".into(),
                args: vec![Expr::Literal(Literal::String(field)), src],
                distinct: false,
                filter: None,
                over: None,
            });
        }
        if self.consume_kw("POSITION") {
            self.expect_token(Token::LParen)?;
            let sub = self.parse_concat()?;
            self.expect_kw("IN")?;
            let target = self.parse_expr()?;
            self.expect_token(Token::RParen)?;
            return Ok(Expr::Function {
                name: "strpos".into(),
                args: vec![target, sub],
                distinct: false,
                filter: None,
                over: None,
            });
        }
        if self.peek_kw("ARRAY") && self.peek_next() == &Token::LBracket {
            self.advance(); // ARRAY
            self.advance(); // [
            let mut elems = Vec::new();
            if self.peek() != &Token::RBracket {
                loop {
                    elems.push(self.parse_expr()?);
                    if self.peek() == &Token::Comma {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            self.expect_token(Token::RBracket)?;
            return Ok(Expr::Function {
                name: "__array".into(),
                args: elems,
                distinct: false,
                filter: None,
                over: None,
            });
        }
        if self.peek_kw("DATE") && matches!(self.peek_next(), Token::String(_)) {
            self.advance();
            let Token::String(s) = self.advance() else { unreachable!() };
            return Ok(Expr::Cast {
                expr: Box::new(Expr::Literal(Literal::String(s))),
                data_type: DataType::Date,
            });
        }
        if self.peek_kw("TIME") && matches!(self.peek_next(), Token::String(_)) {
            self.advance();
            let Token::String(s) = self.advance() else { unreachable!() };
            return Ok(Expr::Cast {
                expr: Box::new(Expr::Literal(Literal::String(s))),
                data_type: DataType::Time,
            });
        }
        if self.peek_kw("UUID") && matches!(self.peek_next(), Token::String(_)) {
            self.advance();
            let Token::String(s) = self.advance() else { unreachable!() };
            return Ok(Expr::Cast {
                expr: Box::new(Expr::Literal(Literal::String(s))),
                data_type: DataType::Uuid,
            });
        }
        if self.peek_kw("DECIMAL") && matches!(self.peek_next(), Token::String(_)) {
            self.advance();
            let Token::String(s) = self.advance() else { unreachable!() };
            return Ok(Expr::Cast {
                expr: Box::new(Expr::Literal(Literal::String(s))),
                data_type: DataType::Decimal,
            });
        }
        if self.consume_kw("CAST") {
            self.expect_token(Token::LParen)?;
            let expr = self.parse_expr()?;
            self.expect_kw("AS")?;
            let (dt, _, _) = self.parse_data_type()?;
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
                    let (dt, _, _) = self.parse_data_type()?;
                    e = Expr::Cast {
                        expr: Box::new(e),
                        data_type: dt,
                    };
                }
                Ok(e)
            }
            Token::Ident(name) => {
                if self.peek() == &Token::LParen {
                    return self.parse_function_call(name);
                }

                if self.peek() == &Token::Dot {
                    self.advance();
                    let col = self.expect_ident()?;
                    if self.peek() == &Token::LParen {
                        // Schema-qualified function call (e.g., `pg_catalog.format_type(...)`)
                        return self.parse_function_call(col);
                    }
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

    fn parse_function_call(&mut self, name: String) -> Result<Expr> {
        self.expect_token(Token::LParen)?;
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
        let filter = if self.consume_kw("FILTER") {
            self.expect_token(Token::LParen)?;
            self.expect_kw("WHERE")?;
            let cond = self.parse_expr()?;
            self.expect_token(Token::RParen)?;
            Some(Box::new(cond))
        } else {
            None
        };
        let over = if self.consume_kw("OVER") {
            self.expect_token(Token::LParen)?;
            let mut partition_by = Vec::new();
            if self.consume_kw("PARTITION") {
                self.expect_kw("BY")?;
                loop {
                    partition_by.push(self.parse_expr()?);
                    if self.peek() == &Token::Comma {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            let order_by = if self.consume_kw("ORDER") {
                self.expect_kw("BY")?;
                self.parse_order_by_list()?
            } else {
                Vec::new()
            };
            let frame = if self.consume_kw("ROWS") || self.consume_kw("RANGE") {
                if self.consume_kw("BETWEEN") {
                    let start = self.parse_window_frame_bound()?;
                    self.expect_kw("AND")?;
                    let end = self.parse_window_frame_bound()?;
                    Some(WindowFrame { start, end })
                } else {
                    let start = self.parse_window_frame_bound()?;
                    Some(WindowFrame {
                        start,
                        end: WindowFrameBound::CurrentRow,
                    })
                }
            } else {
                None
            };
            self.expect_token(Token::RParen)?;
            Some(WindowSpec {
                partition_by,
                order_by,
                frame,
            })
        } else {
            None
        };
        Ok(Expr::Function {
            name: name.to_ascii_lowercase(),
            args,
            distinct,
            filter,
            over,
        })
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
            | "ON"
            | "RETURNING"
    )
}

fn function(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function { name: name.into(), args, distinct: false, filter: None, over: None }
}

fn quantified_op_name(op: BinaryOp) -> Option<&'static str> {
    Some(match op {
        BinaryOp::Eq => "=",
        BinaryOp::Ne => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::Le => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::Ge => ">=",
        _ => return None,
    })
}

/// Whether `e` is an `INTERVAL` literal, or a sum or multiple of some.
fn is_interval(e: &Expr) -> bool {
    match e {
        Expr::Function { name, .. } => name == "__interval",
        Expr::UnaryOp { op: UnaryOp::Neg, expr } => is_interval(expr),
        Expr::BinaryOp { left, op: BinaryOp::Add | BinaryOp::Sub, right } => {
            is_interval(left) && is_interval(right)
        }
        Expr::BinaryOp { left, op: BinaryOp::Mul, right } => is_interval(left) != is_interval(right),
        Expr::BinaryOp { left, op: BinaryOp::Div, right } => is_interval(left) && !is_interval(right),
        _ => false,
    }
}

/// `value + interval`, or `value - interval`. A month has no fixed length, so months are kept
/// apart from the seconds.
fn add_interval(value: Expr, interval: &Expr, subtract: bool) -> Expr {
    fn part(e: &Expr, name: &str) -> Expr {
        match e {
            Expr::Function { name: n, args, .. } if n == "__interval" => function(name, args.clone()),
            Expr::UnaryOp { op, expr } if is_interval(e) => {
                Expr::UnaryOp { op: *op, expr: Box::new(part(expr, name)) }
            }
            Expr::BinaryOp { left, op, right } if is_interval(e) => Expr::BinaryOp {
                left: Box::new(part(left, name)),
                op: *op,
                right: Box::new(part(right, name)),
            },
            other => other.clone(),
        }
    }
    let signed = |name| {
        let e = part(interval, name);
        if subtract {
            Expr::UnaryOp { op: UnaryOp::Neg, expr: Box::new(e) }
        } else {
            e
        }
    };
    function("__add_interval", vec![value, signed("__interval_months"), signed("__interval_secs")])
}

fn is_table_alias_boundary(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "ON" | "WHERE"
            | "USING"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "NATURAL"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "RETURNING"
            | "SET"
            | "FROM"
    )
}
