mod ddl;
pub use ddl::is_path_key;
mod expr;
mod json;
mod parameters;
mod query;

use dovetail_common::stack::{self, MAX_LEVELS};
use dovetail_common::sql_type::PINNED_TYPE;
use dovetail_common::unicode::Encoding;
use dovetail_common::{DovetailError, Result, SqlType};

use crate::ast::*;
use crate::lexer::{tokens_to_sql, tokenize, tokenize_with_offsets, Token};

struct Parser {
    tokens: Vec<Token>,
    offsets: Vec<usize>,
    sql: String,
    pos: usize,
    depth: usize,
    /// How many queries the current one is inside of, with itself.
    queries: usize,
    /// The most levels below the current one in what was read at it so far.
    levels: usize,
    /// `SELECT .. INTO [TEMPORARY] name`
    into: Option<(String, bool)>,
    /// The names of types that only the catalog knows, and which tokens they are.
    named_types: Vec<(usize, usize, String)>,
}

pub fn parse_sql(sql: &str) -> Result<Statement> {
    let mut parser = Parser::new(sql)?;
    let stmt = parser.parse_statement()?;
    while parser.consume_token(&Token::Semicolon) {}
    parser.expect_end()?;
    Ok(stmt)
}

pub fn parse_expr_sql(sql: &str) -> Result<Expr> {
    let mut parser = Parser::new(sql)?;
    let expr = parser.parse_expr()?;
    parser.expect_end()?;
    Ok(expr)
}

pub fn parse_type_sql(sql: &str) -> Result<SqlType> {
    let mut parser = Parser::new(sql)?;
    let ty = parser.parse_type()?;
    parser.expect_end()?;
    Ok(ty)
}

/// Writes the types that only the catalog knows by their numbers. `sql` is a query or an expression, and
/// `number` gives that of a name and if it stands for the array type, or `None` if it is no type.
pub fn pin_types(sql: &str, is_query: bool, number: &dyn Fn(&str) -> Result<Option<(i32, bool)>>) -> Result<String> {
    let mut parser = Parser::new(sql)?;
    if is_query {
        parser.parse_statement()?;
    } else {
        parser.parse_expr()?;
    }
    if parser.named_types.is_empty() {
        return Ok(sql.to_owned());
    }
    let mut tokens = parser.tokens;
    parser.named_types.sort();
    for (start, end, name) in parser.named_types.iter().rev() {
        let Some((oid, is_array)) = number(name)? else { continue };
        let mut new = vec![Token::Quoted(format!("{PINNED_TYPE}{oid}"))];
        if is_array {
            new.extend([Token::LBracket, Token::RBracket]);
        }
        tokens.splice(*start..*end, new);
    }
    Ok(tokens_to_sql(&tokens))
}

/// Replaces the texts of literals. `replace` gives the new one, if there is one. It gets the text and a
/// function that gives `sql` with another text in this place.
pub fn replace_literals(sql: &str, replace: &dyn Fn(&str, &dyn Fn(&str) -> String) -> Result<Option<String>>) -> Result<String> {
    let tokens = tokenize(sql)?;
    let mut result = tokens.clone();
    for i in 0..tokens.len() {
        let Token::String(text) = &tokens[i] else { continue };
        let with = |new: &str| {
            let mut changed = tokens.clone();
            changed[i] = Token::String(new.to_owned());
            tokens_to_sql(&changed)
        };
        if let Some(new) = replace(text, &with)? {
            result[i] = Token::String(new);
        }
    }
    Ok(tokens_to_sql(&result))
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
        if let Token::Ident(name) | Token::Quoted(name) = &tokens[i] {
            if is_column && name == old {
                let plain = new.chars().all(|c| (c.is_alphanumeric() || c == '_') && !c.is_ascii_uppercase())
                    && !new.starts_with(|c: char| c.is_numeric())
                    && !is_reserved(new);
                tokens[i] = if plain { Token::Ident(new.to_owned()) } else { Token::Quoted(new.to_owned()) };
            }
        }
    }
    Ok(tokens_to_sql(&tokens))
}

/// Keywords that cannot be the name of a column or an alias without `AS` unless they are quoted.
pub fn is_reserved(word: &str) -> bool {
    const RESERVED: &[&str] = &[
        "ALL", "ANALYSE", "ANALYZE", "AND", "ANY", "ARRAY", "AS", "ASC", "ASYMMETRIC", "BOTH", "CASE", "CAST", "CHECK",
        "COLLATE", "COLUMN", "CONSTRAINT", "CREATE", "CURRENT_CATALOG", "CURRENT_DATE", "CURRENT_ROLE", "CURRENT_TIME",
        "CURRENT_TIMESTAMP", "CURRENT_USER", "DEFAULT", "DEFERRABLE", "DESC", "DISTINCT", "DO", "ELSE", "END",
        "EXCEPT", "FALSE", "FETCH", "FOR", "FOREIGN", "FROM", "GRANT", "GROUP", "HAVING", "IN", "INITIALLY",
        "INTERSECT", "INTO", "LATERAL", "LEADING", "LIMIT", "LOCALTIME", "LOCALTIMESTAMP", "NOT", "NULL", "OFFSET",
        "ON", "ONLY", "OR", "ORDER", "PLACING", "PRIMARY", "REFERENCES", "RETURNING", "SELECT", "SESSION_USER", "SOME",
        "SYMMETRIC", "TABLE", "THEN", "TO", "TRAILING", "TRUE", "UNION", "UNIQUE", "USER", "USING", "VARIADIC", "WHEN",
        "WHERE", "WINDOW", "WITH",
    ];
    word.len() <= 17 && RESERVED.iter().any(|r| r.eq_ignore_ascii_case(word))
}

/// Words that start something else after a table or an expression, so they cannot be an alias without `AS`.
fn is_reserved_as_alias(word: &str) -> bool {
    const WORDS: &[&str] = &[
        "CROSS", "FULL", "ILIKE", "INNER", "IS", "ISNULL", "JOIN", "LEFT", "LIKE", "NATURAL", "NOTNULL", "OUTER",
        "OVERLAPS", "RIGHT", "SIMILAR", "SET", "TABLESAMPLE", "VALUES", "BETWEEN", "OVER", "FILTER", "WITHIN",
        "OPERATOR",
    ];
    is_reserved(word) || WORDS.iter().any(|r| r.eq_ignore_ascii_case(word))
}

impl Parser {
    fn new(sql: &str) -> Result<Self> {
        let (tokens, offsets) = tokenize_with_offsets(sql)?;
        Ok(Parser { tokens, offsets, sql: sql.to_owned(), pos: 0, depth: 0, queries: 0, levels: 0, into: None, named_types: vec![] })
    }

    fn peek(&self) -> &Token {
        self.peek_at(0)
    }

    fn peek_at(&self, ahead: usize) -> &Token {
        self.tokens.get(self.pos + ahead).unwrap_or(&Token::Eof)
    }

    fn advance(&mut self) -> Token {
        let token = self.peek().clone();
        self.pos = (self.pos + 1).min(self.tokens.len());
        token
    }

    fn position(&self) -> usize {
        self.pos
    }

    fn rewind(&mut self, position: usize) {
        self.pos = position;
        self.named_types.retain(|t| t.0 < position);
    }

    fn peek_kw(&self, kw: &str) -> bool {
        self.peek_kw_at(0, kw)
    }

    fn peek_kw_at(&self, ahead: usize, kw: &str) -> bool {
        matches!(self.peek_at(ahead), Token::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn consume_kw(&mut self, kw: &str) -> bool {
        let found = self.peek_kw(kw);
        self.pos += found as usize;
        found
    }

    /// Consumes all of the keywords or none.
    fn consume_kws(&mut self, kws: &[&str]) -> bool {
        let found = kws.iter().enumerate().all(|(i, kw)| self.peek_kw_at(i, kw));
        if found {
            self.pos += kws.len();
        }
        found
    }

    fn consume_token(&mut self, token: &Token) -> bool {
        let found = self.peek() == token;
        self.pos += found as usize;
        found
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.consume_kw(kw) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn expect_token(&mut self, token: Token) -> Result<()> {
        if self.consume_token(&token) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn expect_end(&self) -> Result<()> {
        match self.peek() {
            Token::Eof => Ok(()),
            _ => Err(self.unexpected()),
        }
    }

    fn no_into(&self) -> Result<()> {
        match self.into {
            None => Ok(()),
            Some(_) => Err(DovetailError::syntax("SELECT ... INTO is not allowed here")),
        }
    }

    /// A query that is a statement.
    fn queried(&mut self, select: SelectStmt) -> Statement {
        match self.into.take() {
            None => Statement::Select(select),
            Some((name, temporary)) => {
                Statement::CreateTable(CreateTableStmt { name, temporary, as_query: Some(Box::new(select)), ..CreateTableStmt::new() })
            }
        }
    }

    fn unexpected(&self) -> DovetailError {
        self.unexpected_at(self.pos)
    }

    /// Like `unexpected`, for the token that was just taken.
    fn unexpected_before(&self) -> DovetailError {
        self.unexpected_at(self.pos.saturating_sub(1))
    }

    fn unexpected_at(&self, pos: usize) -> DovetailError {
        let start = self.offsets.get(pos).copied().unwrap_or(self.sql.len());
        let end = self.offsets.get(pos + 1).copied().unwrap_or(self.sql.len());
        let text = self.sql[start..end].trim_end();
        DovetailError::syntax(match text {
            "" => "syntax error at end of input".to_owned(),
            text => format!("syntax error at or near \"{text}\""),
        })
    }

    /// The text of the tokens from `start` up to the current one.
    fn text_since(&self, start: usize) -> String {
        tokens_to_sql(&self.tokens[start..self.pos])
    }

    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if stack::is_low() {
            return stack::grow(|| self.nested(f));
        }
        let before = std::mem::take(&mut self.levels);
        self.depth += 1;
        let result = self.check_levels().and_then(|_| f(self));
        self.depth -= 1;
        self.levels = before.max(self.levels + 1);
        result
    }

    /// Counts a link of a chain like `1 + 1 + 1`, which puts all before it one level deeper.
    fn link(&mut self) -> Result<()> {
        self.levels += 1;
        self.check_levels()
    }

    fn check_levels(&self) -> Result<()> {
        if self.depth + self.levels > MAX_LEVELS {
            return Err(DovetailError::sql("54001", "stack depth limit exceeded"));
        }
        Ok(())
    }

    fn comma_list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.consume_token(&Token::Comma) {
            items.push(item(self)?);
        }
        Ok(items)
    }

    /// A name that is not a reserved word.
    fn expect_ident(&mut self) -> Result<String> {
        match self.advance() {
            Token::Quoted(s) => Ok(s),
            Token::Ident(s) if !is_reserved(&s) => Ok(s),
            _ => Err(self.unexpected_before()),
        }
    }

    /// A name where also reserved words are allowed, as after `AS`.
    fn parse_label(&mut self) -> Result<String> {
        match self.advance() {
            Token::Quoted(s) | Token::Ident(s) => Ok(s),
            _ => Err(self.unexpected_before()),
        }
    }

    /// `[AS] alias`
    fn parse_alias(&mut self) -> Result<Option<String>> {
        if self.consume_kw("AS") {
            return self.parse_label().map(Some);
        }
        match self.peek() {
            Token::Quoted(_) => self.expect_ident().map(Some),
            Token::Ident(s) if !is_reserved_as_alias(s) => self.expect_ident().map(Some),
            _ => Ok(None),
        }
    }

    fn parse_ident_list(&mut self) -> Result<Vec<String>> {
        self.expect_token(Token::LParen)?;
        let names = self.comma_list(|p| p.expect_ident())?;
        self.expect_token(Token::RParen)?;
        Ok(names)
    }

    /// The name of a table, view or index, with its schema if that is given. SQLite's `main` is `public`.
    fn parse_qualified_name(&mut self) -> Result<String> {
        let (mut name, mut parts) = (self.expect_ident()?, 1);
        while self.consume_token(&Token::Dot) {
            let part = self.parse_label()?;
            let schema = if name == "main" { "public" } else { &name };
            name = format!("{schema}.{part}");
            parts += 1;
        }
        if parts > 3 {
            return Err(DovetailError::syntax(format!("improper qualified name (too many dotted names): {name}")));
        }
        Ok(name)
    }

    fn parse_if_exists(&mut self) -> bool {
        self.consume_kws(&["IF", "EXISTS"])
    }

    fn parse_if_not_exists(&mut self) -> bool {
        self.consume_kws(&["IF", "NOT", "EXISTS"])
    }

    fn parse_statement(&mut self) -> Result<Statement> {
        let stmt = self.parse_any_statement()?;
        self.no_into()?;
        Ok(stmt)
    }

    fn parse_any_statement(&mut self) -> Result<Statement> {
        let Token::Ident(word) = self.peek().clone() else {
            return match self.peek() {
                Token::LParen => self.parse_select().map(|s| self.queried(s)),
                _ => Err(self.unexpected()),
            };
        };
        let word = word.to_ascii_uppercase();
        if matches!(word.as_str(), "SELECT" | "VALUES" | "TABLE") {
            return self.parse_select().map(|s| self.queried(s));
        }
        self.advance();
        Ok(match word.as_str() {
            "WITH" => {
                let ctes = self.parse_ctes()?;
                self.no_into()?;
                if self.at_change() {
                    self.parse_change(ctes)?
                } else {
                    let mut select = self.parse_select()?;
                    select.ctes.splice(0..0, ctes);
                    self.queried(select)
                }
            }
            "INSERT" => Statement::Insert(self.parse_insert(vec![])?),
            "UPDATE" => Statement::Update(self.parse_update(vec![])?),
            "DELETE" => Statement::Delete(self.parse_delete(vec![])?),
            "MERGE" => Statement::Merge(Box::new(self.parse_merge(vec![])?)),
            "EXPLAIN" => {
                let mut options = match self.peek() == &Token::LParen
                    && matches!(self.peek_at(1), Token::Ident(w) if !is_reserved(w) || w.eq_ignore_ascii_case("ANALYZE"))
                {
                    true => self.parse_explain_options()?,
                    false => {
                        let analyze = self.consume_kw("ANALYZE");
                        let verbose = self.consume_kw("VERBOSE");
                        ExplainStmt { statement: Statement::Checkpoint, analyze, verbose, costs: true, timing: analyze, summary: analyze, json: false }
                    }
                };
                options.statement = self.nested(|p| p.parse_statement())?;
                Statement::Explain(Box::new(options))
            }
            "SHOW" => self.parse_show()?,
            "SET" => self.parse_set()?,
            "RESET" if self.consume_kw("ALL") => Statement::Reset(None),
            "RESET" => Statement::Reset(Some(self.parse_setting_name()?)),
            "DISCARD" => {
                self.expect_kw("ALL")?;
                Statement::DiscardAll
            }
            "DEALLOCATE" => {
                self.consume_kw("PREPARE");
                Statement::Deallocate(if self.consume_kw("ALL") { None } else { Some(self.expect_ident()?) })
            }
            "CLOSE" => Statement::CloseCursor(if self.consume_kw("ALL") { None } else { Some(self.expect_ident()?) }),
            "DECLARE" => self.parse_declare()?,
            "PREPARE" => self.parse_prepare()?,
            "EXECUTE" => self.parse_execute()?,
            "FETCH" | "MOVE" => self.parse_fetch(word == "MOVE")?,
            "LOCK" => self.parse_lock()?,
            "UNLISTEN" => {
                Statement::Unlisten(if self.consume_token(&Token::Op("*")) { None } else { Some(self.expect_ident()?) })
            }
            "LISTEN" => Statement::Listen(self.expect_ident()?),
            "NOTIFY" => {
                let channel = self.expect_ident()?;
                let payload = match self.consume_token(&Token::Comma) {
                    true => match self.advance() {
                        Token::String(payload) => Some(payload),
                        _ => return Err(self.unexpected_before()),
                    },
                    false => None,
                };
                Statement::Notify { channel, payload }
            }
            "DESCRIBE" | "DESC" => Statement::DescribeTable(self.parse_qualified_name()?),
            "PRAGMA" => {
                let name = self.expect_ident()?.to_ascii_lowercase();
                let parenthesis = self.consume_token(&Token::LParen);
                let arg = if parenthesis || self.consume_token(&Token::Op("=")) {
                    match self.advance() {
                        Token::Ident(s) | Token::Quoted(s) | Token::String(s) | Token::Number(s) => Some(s),
                        _ => return Err(self.unexpected_before()),
                    }
                } else {
                    None
                };
                if parenthesis {
                    self.expect_token(Token::RParen)?;
                }
                Statement::Pragma { name, arg }
            }
            "COPY" => self.parse_copy()?,
            "BEGIN" | "START" => {
                if word == "START" {
                    self.expect_kw("TRANSACTION")?;
                } else if !self.parse_transaction_word() {
                    let _ = self.consume_kw("IMMEDIATE") || self.consume_kw("DEFERRED") || self.consume_kw("EXCLUSIVE");
                    self.parse_transaction_word();
                }
                let is_start = word == "START";
                Statement::Begin(TransactionModes { is_start, ..self.parse_transaction_modes()? })
            }
            "COMMIT" | "END" => {
                self.parse_transaction_word();
                Statement::Commit { chain: self.parse_chain()? }
            }
            "ROLLBACK" | "ABORT" => {
                self.parse_transaction_word();
                if word == "ROLLBACK" && self.consume_kw("TO") {
                    self.consume_kw("SAVEPOINT");
                    return Ok(Statement::RollbackToSavepoint(self.expect_ident()?));
                }
                Statement::Rollback { chain: self.parse_chain()? }
            }
            "SAVEPOINT" => Statement::Savepoint(self.expect_ident()?),
            "RELEASE" => {
                self.consume_kw("SAVEPOINT");
                Statement::ReleaseSavepoint(self.expect_ident()?)
            }
            "CHECKPOINT" => Statement::Checkpoint,
            "VACUUM" => {
                if self.consume_kw("INTO") {
                    return Ok(Statement::VacuumInto(self.parse_expr()?));
                }
                // The options and the tables change what PostgreSQL cleans up, not the data.
                if self.consume_token(&Token::LParen) {
                    self.comma_list(|p| p.parse_label())?;
                    self.expect_token(Token::RParen)?;
                }
                while ["FULL", "FREEZE", "VERBOSE", "ANALYZE"].iter().any(|kw| self.consume_kw(kw)) {}
                let mut tables = vec![];
                if self.peek() != &Token::Eof && self.peek() != &Token::Semicolon {
                    tables = self.comma_list(|p| {
                        let table = p.parse_qualified_name()?;
                        if p.consume_token(&Token::LParen) {
                            p.comma_list(|p| p.expect_ident())?;
                            p.expect_token(Token::RParen)?;
                        }
                        Ok(table)
                    })?;
                }
                Statement::Vacuum(tables)
            }
            "ANALYZE" => {
                let end = matches!(self.peek(), Token::Eof | Token::Semicolon);
                Statement::Analyze { table_name: if end { None } else { Some(self.parse_qualified_name()?) } }
            }
            "CREATE" => self.parse_create()?,
            "ALTER" => self.parse_alter()?,
            "COMMENT" => self.parse_comment()?,
            "REFRESH" => self.parse_refresh()?,
            "DROP" => self.parse_drop()?,
            "REINDEX" => self.parse_reindex()?,
            "TRUNCATE" => {
                self.consume_kw("TABLE");
                self.consume_kw("ONLY");
                let names = self.comma_list(|p| p.parse_qualified_name())?;
                let restart_identity = self.consume_kws(&["RESTART", "IDENTITY"]);
                if !restart_identity {
                    self.consume_kws(&["CONTINUE", "IDENTITY"]);
                }
                let cascade = self.parse_cascade();
                Statement::TruncateTable { names, restart_identity, cascade }
            }
            _ => {
                const KNOWN: &[&str] = &[
                    "CALL", "CLUSTER", "DO", "GRANT", "IMPORT", "LOAD",
                    "REASSIGN", "REFRESH", "REVOKE", "SECURITY",
                ];
                self.rewind(self.pos - 1);
                return Err(match KNOWN.contains(&word.as_str()) {
                    true => DovetailError::unsupported(word),
                    false => self.unexpected(),
                });
            }
        })
    }

    /// After `PREPARE`
    fn parse_prepare(&mut self) -> Result<Statement> {
        if self.peek_kw("TRANSACTION") && matches!(self.peek_at(1), Token::String(_)) {
            return Err(DovetailError::unsupported("PREPARE TRANSACTION"));
        }
        let name = self.expect_ident()?;
        let mut types = vec![];
        if self.consume_token(&Token::LParen) {
            types = self.comma_list(|p| p.parse_type())?;
            self.expect_token(Token::RParen)?;
        }
        self.expect_kw("AS")?;
        let start = self.pos;
        let statement = Box::new(self.nested(|p| p.parse_statement())?);
        if !statement.is_preparable() {
            self.rewind(start);
            return Err(self.unexpected());
        }
        Ok(Statement::Prepare { name, types, statement })
    }

    /// After `EXECUTE`
    fn parse_execute(&mut self) -> Result<Statement> {
        let name = self.expect_ident()?;
        let mut args = vec![];
        if self.consume_token(&Token::LParen) {
            args = self.parse_expr_list()?;
            self.expect_token(Token::RParen)?;
        }
        Ok(Statement::Execute { name, args })
    }

    /// After `DECLARE`
    fn parse_declare(&mut self) -> Result<Statement> {
        let name = self.expect_ident()?;
        let mut scroll = None;
        loop {
            if self.consume_kws(&["NO", "SCROLL"]) {
                scroll = Some(false);
            } else if self.consume_kw("SCROLL") {
                scroll = Some(true);
            } else if self.consume_kw("BINARY") {
                return Err(DovetailError::unsupported("DECLARE BINARY"));
            } else if !(self.consume_kw("INSENSITIVE") || self.consume_kw("ASENSITIVE")) {
                break;
            }
        }
        self.expect_kw("CURSOR")?;
        let hold = self.consume_kws(&["WITH", "HOLD"]);
        if !hold {
            self.consume_kws(&["WITHOUT", "HOLD"]);
        }
        self.expect_kw("FOR")?;
        let start = self.pos;
        match self.nested(|p| p.parse_statement())? {
            query @ Statement::Select(_) => Ok(Statement::DeclareCursor { name, hold, scroll, query: Box::new(query) }),
            _ => {
                self.rewind(start);
                Err(self.unexpected())
            }
        }
    }

    /// After `FETCH` or `MOVE`
    fn parse_fetch(&mut self, is_move: bool) -> Result<Statement> {
        use FetchDirection::*;
        let number = |p: &mut Self| -> Result<Option<i64>> {
            if p.consume_kw("ALL") {
                return Ok(Some(i64::MAX));
            }
            let minus = p.consume_token(&Token::Op("-"));
            match p.peek().clone() {
                Token::Number(n) => {
                    p.advance();
                    let n: i64 = n.parse().map_err(|_| p.unexpected_before())?;
                    Ok(Some(if minus { -n } else { n }))
                }
                _ if minus => Err(p.unexpected()),
                _ => Ok(None),
            }
        };
        let needed = |p: &mut Self| number(p)?.ok_or_else(|| p.unexpected());
        // Most of the words may also be the name of the cursor.
        let is_name = matches!(self.peek_at(1), Token::Eof | Token::Semicolon);
        let direction = match self.peek().clone() {
            Token::Ident(word) if !is_name => {
                let known = match word.to_ascii_uppercase().as_str() {
                    "NEXT" => Some(Forward(1)),
                    "PRIOR" => Some(Forward(-1)),
                    "FIRST" => Some(Absolute(1)),
                    "LAST" => Some(Absolute(-1)),
                    "ABSOLUTE" | "RELATIVE" | "FORWARD" | "BACKWARD" => {
                        self.advance();
                        let direction = match word.to_ascii_uppercase().as_str() {
                            "ABSOLUTE" => Absolute(needed(self)?),
                            "RELATIVE" => Relative(needed(self)?),
                            "FORWARD" => Forward(number(self)?.unwrap_or(1)),
                            _ => Forward(-number(self)?.unwrap_or(1)),
                        };
                        self.rewind(self.pos - 1);
                        Some(direction)
                    }
                    "ALL" => Some(Forward(i64::MAX)),
                    _ => None,
                };
                if known.is_some() {
                    self.advance();
                }
                known.unwrap_or(Forward(1))
            }
            _ => Forward(number(self)?.unwrap_or(1)),
        };
        let _ = self.consume_kw("FROM") || self.consume_kw("IN");
        Ok(Statement::Fetch { name: self.expect_ident()?, direction, is_move })
    }

    /// After `LOCK`
    fn parse_lock(&mut self) -> Result<Statement> {
        self.consume_kw("TABLE");
        let names = self.comma_list(|p| {
            p.consume_kw("ONLY");
            let name = p.parse_qualified_name()?;
            p.consume_token(&Token::Op("*"));
            Ok(name)
        })?;
        let mut is_strong = true;
        if self.consume_kw("IN") {
            const MODES: &[(&[&str], bool)] = &[
                (&["ACCESS", "SHARE"], false),
                (&["ROW", "SHARE"], false),
                (&["ROW", "EXCLUSIVE"], false),
                (&["SHARE", "UPDATE", "EXCLUSIVE"], true),
                (&["SHARE", "ROW", "EXCLUSIVE"], true),
                (&["SHARE"], true),
                (&["ACCESS", "EXCLUSIVE"], true),
                (&["EXCLUSIVE"], true),
            ];
            let Some((_, strong)) = MODES.iter().find(|(words, _)| self.consume_kws(words)) else { return Err(self.unexpected()) };
            is_strong = *strong;
            self.expect_kw("MODE")?;
        }
        Ok(Statement::LockTable { names, is_strong, nowait: self.consume_kw("NOWAIT") })
    }

    fn parse_transaction_word(&mut self) -> bool {
        self.consume_kw("TRANSACTION") || self.consume_kw("WORK")
    }

    /// The options of EXPLAIN in parentheses. The last one counts if there are several with the same name.
    /// The statement is still to be read.
    fn parse_explain_options(&mut self) -> Result<ExplainStmt> {
        const SWITCHES: [&str; 10] = ["analyze", "verbose", "costs", "settings", "generic_plan", "buffers", "wal", "timing", "summary", "memory"];
        let mut switches = [None; SWITCHES.len()];
        let (mut json, mut serialize) = (false, false);
        self.expect_token(Token::LParen)?;
        loop {
            // `ANALYZE` is reserved.
            let name = if self.consume_kw("ANALYZE") { "analyze".into() } else { self.expect_ident()?.to_ascii_lowercase() };
            let value = match self.peek() {
                Token::Comma | Token::RParen => None,
                _ => match self.advance() {
                    Token::Ident(s) | Token::Quoted(s) | Token::String(s) | Token::Number(s) => Some(s.to_ascii_lowercase()),
                    _ => return Err(self.unexpected_before()),
                },
            };
            let value = value.as_deref();
            match (&name[..], value) {
                (name, value) if SWITCHES.contains(&name) => {
                    let is_on = match value {
                        None | Some("true" | "on" | "1") => true,
                        Some("false" | "off" | "0") => false,
                        _ => return Err(DovetailError::sql("42601", format!("{name} requires a Boolean value"))),
                    };
                    SWITCHES.iter().zip(&mut switches).filter(|(own, _)| **own == name).for_each(|(_, switch)| *switch = Some(is_on));
                }
                ("serialize", Some("none")) => serialize = false,
                ("serialize", None | Some("text" | "binary")) => serialize = true,
                ("format", Some("text")) => json = false,
                ("format", Some("json")) => json = true,
                ("format", Some(value @ ("xml" | "yaml"))) => return Err(DovetailError::unsupported(&format!("EXPLAIN (FORMAT {value})"))),
                ("format", None) => return Err(DovetailError::sql("42601", "format requires a parameter")),
                ("serialize" | "format", Some(value)) => {
                    return Err(DovetailError::sql("22023", format!("unrecognized value for EXPLAIN option \"{name}\": \"{value}\"")));
                }
                _ => return Err(DovetailError::sql("42601", format!("unrecognized EXPLAIN option \"{name}\""))),
            }
            if !self.consume_token(&Token::Comma) {
                break;
            }
        }
        self.expect_token(Token::RParen)?;
        let [analyze, verbose, costs, _, generic_plan, _, wal, timing, summary, _] = switches;
        let is_on = |switch: Option<bool>| switch == Some(true);
        let analyze = is_on(analyze);
        for (name, needs) in [("WAL", is_on(wal)), ("TIMING", is_on(timing)), ("SERIALIZE", serialize)] {
            if needs && !analyze {
                return Err(DovetailError::sql("22023", format!("EXPLAIN option {name} requires ANALYZE")));
            }
        }
        if analyze && is_on(generic_plan) {
            return Err(DovetailError::sql("22023", "EXPLAIN options ANALYZE and GENERIC_PLAN cannot be used together"));
        }
        Ok(ExplainStmt {
            statement: Statement::Checkpoint,
            analyze,
            verbose: is_on(verbose),
            costs: costs.unwrap_or(true),
            timing: timing.unwrap_or(analyze),
            summary: summary.unwrap_or(analyze),
            json,
        })
    }

    fn parse_chain(&mut self) -> Result<bool> {
        if self.consume_kws(&["AND", "CHAIN"]) {
            return Ok(true);
        }
        self.consume_kws(&["AND", "NO", "CHAIN"]);
        Ok(false)
    }

    fn parse_transaction_modes(&mut self) -> Result<TransactionModes> {
        let mut modes = TransactionModes::default();
        loop {
            if self.consume_kws(&["ISOLATION", "LEVEL"]) {
                modes.isolation = Some(if self.consume_kws(&["READ", "COMMITTED"]) {
                    "read committed"
                } else if self.consume_kws(&["READ", "UNCOMMITTED"]) {
                    "read uncommitted"
                } else if self.consume_kws(&["REPEATABLE", "READ"]) {
                    "repeatable read"
                } else if self.consume_kw("SERIALIZABLE") {
                    "serializable"
                } else {
                    return Err(self.unexpected());
                });
            } else if self.consume_kws(&["READ", "ONLY"]) {
                modes.read_only = Some(true);
            } else if self.consume_kws(&["READ", "WRITE"]) {
                modes.read_only = Some(false);
            } else if !self.consume_kws(&["NOT", "DEFERRABLE"]) && !self.consume_kw("DEFERRABLE") {
                return Ok(modes);
            }
            self.consume_token(&Token::Comma);
        }
    }

    fn parse_show(&mut self) -> Result<Statement> {
        let kind = if self.consume_kw("TABLES") {
            ShowKind::Tables
        } else if self.consume_kw("VIEWS") {
            ShowKind::Views
        } else if self.consume_kw("TRIGGERS") {
            ShowKind::Triggers
        } else if self.consume_kw("INDEXES") || self.consume_kw("INDEX") {
            let named = self.consume_kw("FROM") || self.consume_kw("ON");
            ShowKind::Indexes(if named { Some(self.parse_qualified_name()?) } else { None })
        } else {
            return Ok(Statement::ShowSetting(self.parse_setting_name()?));
        };
        Ok(Statement::Show(kind))
    }

    fn parse_setting_name(&mut self) -> Result<String> {
        if self.consume_kws(&["TIME", "ZONE"]) {
            return Ok("timezone".into());
        }
        if self.consume_kws(&["TRANSACTION", "ISOLATION", "LEVEL"]) {
            return Ok("transaction_isolation".into());
        }
        let mut name = self.parse_label()?;
        while self.consume_token(&Token::Dot) {
            name = format!("{name}.{}", self.parse_label()?);
        }
        Ok(name.to_ascii_lowercase())
    }

    fn parse_set(&mut self) -> Result<Statement> {
        if self.consume_kws(&["SESSION", "CHARACTERISTICS", "AS", "TRANSACTION"]) {
            return Ok(Statement::SetTransaction { modes: self.parse_transaction_modes()?, session: true });
        }
        if self.consume_kw("TRANSACTION") {
            return Ok(Statement::SetTransaction { modes: self.parse_transaction_modes()?, session: false });
        }
        let local = self.consume_kw("LOCAL");
        if !local {
            self.consume_kw("SESSION");
        }
        if self.consume_kw("CONSTRAINTS") {
            let names = if self.consume_kw("ALL") { None } else { Some(self.comma_list(|p| p.parse_qualified_name())?) };
            let deferred = self.consume_kw("DEFERRED");
            if !deferred {
                self.expect_kw("IMMEDIATE")?;
            }
            return Ok(Statement::SetConstraints { names, deferred });
        }
        for word in ["AUTHORIZATION", "ROLE"] {
            if self.consume_kw(word) {
                return Err(DovetailError::unsupported(format!("SET {word}")));
            }
        }
        let is_zone = self.consume_kws(&["TIME", "ZONE"]);
        let name = if is_zone {
            "timezone".to_owned()
        } else if self.consume_kw("NAMES") {
            "client_encoding".to_owned()
        } else {
            let name = self.parse_setting_name()?;
            if !self.consume_token(&Token::Op("=")) {
                self.expect_kw("TO")?;
            }
            name
        };
        if self.consume_kw("DEFAULT") || is_zone && self.consume_kw("LOCAL") {
            return Ok(Statement::Set { name, value: None, local });
        }
        let is_names = name == "search_path";
        let values = self.comma_list(|p| {
            let minus = p.consume_token(&Token::Op("-"));
            Ok(match p.advance() {
                Token::Number(n) if minus => format!("-{n}"),
                Token::Number(n) if !minus => n,
                Token::String(s) | Token::Quoted(s) if is_names => {
                    let is_plain = s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
                    if is_plain && !s.is_empty() { s } else { format!("\"{}\"", s.replace('"', "\"\"")) }
                }
                Token::String(s) | Token::Quoted(s) | Token::Ident(s) if !minus => s,
                _ => return Err(p.unexpected_before()),
            })
        })?;
        Ok(Statement::Set { name, value: Some(values.join(", ")), local })
    }

    fn parse_copy(&mut self) -> Result<Statement> {
        let source = if self.consume_token(&Token::LParen) {
            let query = Box::new(self.parse_select()?);
            self.expect_token(Token::RParen)?;
            CopySource::Query(query)
        } else {
            let name = self.parse_qualified_name()?;
            let columns = match self.peek() {
                Token::LParen => Some(self.parse_ident_list()?),
                _ => None,
            };
            CopySource::Table { name, columns }
        };
        let direction = if self.consume_kw("FROM") {
            CopyDirection::From
        } else {
            self.expect_kw("TO")?;
            CopyDirection::To
        };
        let path = match self.advance() {
            Token::String(path) => Some(path),
            Token::Ident(s) if s.eq_ignore_ascii_case("STDIN") || s.eq_ignore_ascii_case("STDOUT") => None,
            _ => return Err(self.unexpected_before()),
        };
        // Files have always been CSV here unless they say otherwise.
        let mut csv = path.is_some();
        let (mut delimiter, mut header, mut null, mut encoding) = (None, false, None, None);
        self.consume_kw("WITH");
        let parenthesis = self.consume_token(&Token::LParen);
        while !matches!(self.peek(), Token::RParen | Token::Eof | Token::Semicolon) {
            let option = self.parse_label()?.to_ascii_uppercase();
            if !matches!(option.as_str(), "CSV" | "HEADER") || matches!(self.peek(), Token::Op("=")) {
                let _ = self.consume_kw("AS") || self.consume_token(&Token::Op("="));
            }
            let mut value = || match self.advance() {
                Token::String(s) | Token::Ident(s) | Token::Number(s) => Ok(s),
                _ => Err(self.unexpected_before()),
            };
            match option.as_str() {
                "FORMAT" => match value()?.to_ascii_lowercase().as_str() {
                    "csv" => csv = true,
                    "text" => csv = false,
                    other => return Err(DovetailError::unsupported(format!("COPY format \"{other}\""))),
                },
                "CSV" => csv = true,
                "HEADER" => {
                    let off = self.consume_kw("FALSE") || self.consume_kw("OFF");
                    let _ = self.consume_kw("TRUE") || self.consume_kw("ON");
                    header = !off;
                }
                "DELIMITER" => {
                    let s = value()?;
                    if s.len() != 1 {
                        return Err(DovetailError::sql("0A000", "COPY delimiter must be a single one-byte character"));
                    }
                    delimiter = s.chars().next();
                }
                "NULL" => null = Some(value()?),
                "ENCODING" => {
                    let name = value()?;
                    encoding = match Encoding::named(&name) {
                        Some(Encoding::Other(other)) if other != "SQL_ASCII" => {
                            return Err(DovetailError::unsupported(format!("COPY with the encoding {other}")));
                        }
                        Some(known) => Some(known),
                        None => {
                            let message = "argument to option \"encoding\" must be a valid encoding name";
                            return Err(DovetailError::sql("22023", message));
                        }
                    };
                }
                other => return Err(DovetailError::unsupported(format!("COPY option {other}"))),
            }
            if parenthesis && !self.consume_token(&Token::Comma) {
                break;
            }
        }
        if parenthesis {
            self.expect_token(Token::RParen)?;
        }
        Ok(Statement::Copy(CopyStmt {
            source,
            direction,
            path,
            csv,
            delimiter: delimiter.unwrap_or(if csv { ',' } else { '\t' }),
            header,
            null: null.unwrap_or_else(|| if csv { "" } else { "\\N" }.into()),
            encoding,
        }))
    }
}
