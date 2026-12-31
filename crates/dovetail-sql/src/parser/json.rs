//! `JSON_OBJECT`, `JSON_VALUE`, `JSON_TABLE` and the other parts of SQL that have words of their own for JSON.

use dovetail_common::{stack, DovetailError, Result, SqlType};

use super::expr::{cast, text};
use super::Parser;
use crate::ast::*;
use crate::lexer::Token;

/// The names of the tables that stand for a `JSON_TABLE`. Nobody else has names like these.
const DOCUMENT: &str = "__json_document";
const ITEMS: &str = "__json_items";

fn json(kind: JsonKind, args: Vec<Expr>, returning: Option<SqlType>) -> Expr {
    Expr::Json(Box::new(JsonExpr { kind, args, returning }))
}

fn column(table: &str, name: &str) -> Expr {
    Expr::Column { table: Some(table.into()), name: name.into(), at: At::NOWHERE }
}

fn call(name: String, args: Vec<Expr>) -> FunctionCall {
    FunctionCall { name, args, ..FunctionCall::default() }
}

/// A column of `JSON_TABLE` or a path with columns.
enum TableColumn {
    Ordinality(String),
    Value { name: String, ty: SqlType, path: String, kind: JsonKind },
    Nested { path: String, columns: Vec<TableColumn> },
}

impl TableColumn {
    fn has_name(&self) -> bool {
        !matches!(self, TableColumn::Nested { .. })
    }
}

impl Parser {
    /// What follows `name(`, up to but without the closing parenthesis. `None` if nothing special does.
    pub(super) fn parse_json_call(&mut self, word: &str) -> Result<Option<Expr>> {
        Ok(Some(match word {
            "JSON_OBJECT" => self.parse_json_object()?,
            "JSON_ARRAY" => self.parse_json_array()?,
            "JSON" => {
                let value = self.parse_json_argument()?;
                json(JsonKind::Parse { unique: self.parse_json_unique()? }, vec![value], None)
            }
            "JSON_SCALAR" => json(JsonKind::Scalar, vec![self.parse_expr()?], None),
            "JSON_SERIALIZE" => {
                let value = self.parse_json_argument()?;
                json(JsonKind::Serialize, vec![value], self.parse_json_returning()?)
            }
            "JSON_EXISTS" | "JSON_VALUE" | "JSON_QUERY" => {
                let document = self.parse_json_argument()?;
                self.expect_token(Token::Comma)?;
                let mut args = vec![document, self.parse_expr()?];
                let names = self.parse_json_passing(&mut args)?;
                let returning = if word == "JSON_EXISTS" { None } else { self.parse_json_returning()? };
                let kind = match word {
                    "JSON_EXISTS" => JsonKind::Exists { names, on_error: self.parse_json_exists_choice()? },
                    "JSON_VALUE" => {
                        let (on_empty, on_error) = self.parse_json_choices(false)?;
                        JsonKind::Value { names, on_empty, on_error }
                    }
                    _ => {
                        let (wrapper, quotes) = self.parse_json_shape()?;
                        let (on_empty, on_error) = self.parse_json_choices(true)?;
                        JsonKind::Query { names, wrapper: wrapper.unwrap_or_default(), omit_quotes: quotes == Some(false), on_empty, on_error }
                    }
                };
                json(kind, args, returning)
            }
            _ => return Ok(None),
        }))
    }

    /// `JSON_ARRAYAGG(value ..)` or `JSON_OBJECTAGG(key: value ..)` after the parenthesis, up to and with
    /// what follows the closing one.
    pub(super) fn parse_json_aggregate(&mut self, is_object: bool) -> Result<Expr> {
        let mut args = vec![if is_object { self.parse_expr()? } else { self.parse_json_argument()? }];
        let mut order_by = vec![];
        if is_object {
            self.expect_json_colon()?;
            args.push(self.parse_json_argument()?);
        } else if self.consume_kws(&["ORDER", "BY"]) {
            order_by = self.parse_order_by_list()?;
        }
        let strict = self.parse_json_nulls(!is_object)?;
        let unique = is_object && self.parse_json_unique()?;
        let returning = self.parse_json_returning()?;
        self.expect_token(Token::RParen)?;
        let mut name = if is_object { "json_object_agg" } else { "json_agg" }.to_owned();
        name += if unique { "_unique" } else { "" };
        name += if strict { "_strict" } else { "" };
        let mut aggregate = FunctionCall { order_by, ..call(name, args) };
        self.parse_call_end(&mut aggregate)?;
        let kind = JsonKind::Aggregate(if is_object { "json_objectagg" } else { "json_arrayagg" });
        Ok(json(kind, vec![Expr::Function(Box::new(aggregate))], returning))
    }

    fn at_json_colon(&self) -> bool {
        self.peek() == &Token::Colon || self.peek_kw("VALUE")
    }

    fn expect_json_colon(&mut self) -> Result<()> {
        if !self.at_json_colon() {
            return Err(self.unexpected());
        }
        self.advance();
        Ok(())
    }

    /// Either pairs of keys and values, or arrays of texts for the function that has the same name.
    fn parse_json_object(&mut self) -> Result<Expr> {
        let mut args = vec![];
        if self.peek() != &Token::RParen && !self.peek_kw("RETURNING") {
            args.push(self.parse_expr()?);
            if !self.at_json_colon() {
                while self.consume_token(&Token::Comma) {
                    args.push(self.parse_expr()?);
                }
                return Ok(Expr::call("json_object", args));
            }
            loop {
                self.expect_json_colon()?;
                args.push(self.parse_json_argument()?);
                if !self.consume_token(&Token::Comma) {
                    break;
                }
                args.push(self.parse_expr()?);
            }
        }
        let strict = self.parse_json_nulls(false)?;
        let unique = self.parse_json_unique()?;
        Ok(json(JsonKind::Object { strict, unique }, args, self.parse_json_returning()?))
    }

    fn parse_json_array(&mut self) -> Result<Expr> {
        if self.at_query() {
            let query = Box::new(self.parse_select()?);
            self.consume_json_format()?;
            let alias = TableAlias { name: Some(ONE_COLUMN.into()), columns: vec!["value".into()] };
            let aggregate = call("json_agg_strict".into(), vec![column(ONE_COLUMN, "value")]);
            let kind = JsonKind::Aggregate("json_array");
            let expr = json(kind, vec![Expr::Function(Box::new(aggregate))], self.parse_json_returning()?);
            return Ok(Expr::ScalarSubquery(Box::new(SelectStmt {
                projection: vec![SelectItem::Expr { expr, alias: None }],
                from: Some(TableFactor::Subquery { query, alias, lateral: false }),
                ..SelectStmt::default()
            })));
        }
        let mut args = vec![];
        if self.peek() != &Token::RParen && !self.peek_kw("RETURNING") {
            args = self.comma_list(|p| p.parse_json_argument())?;
        }
        let strict = self.parse_json_nulls(true)?;
        Ok(json(JsonKind::Array { strict }, args, self.parse_json_returning()?))
    }

    fn consume_json_format(&mut self) -> Result<bool> {
        if !self.consume_kws(&["FORMAT", "JSON"]) {
            return Ok(false);
        }
        if self.consume_kw("ENCODING") {
            let encoding = self.expect_ident()?;
            if !encoding.eq_ignore_ascii_case("utf8") {
                return Err(DovetailError::sql("22023", format!("unrecognized JSON encoding: {encoding}")));
            }
        }
        Ok(true)
    }

    /// `value [FORMAT JSON]`
    fn parse_json_argument(&mut self) -> Result<Expr> {
        let value = self.parse_expr()?;
        Ok(match self.consume_json_format()? {
            true => json(JsonKind::Parse { unique: false }, vec![value], None),
            false => value,
        })
    }

    /// If values that are NULL are left out.
    fn parse_json_nulls(&mut self, default: bool) -> Result<bool> {
        let strict = self.consume_kw("ABSENT");
        if !strict && !self.consume_kw("NULL") {
            return Ok(default);
        }
        self.expect_kw("ON")?;
        self.expect_kw("NULL")?;
        Ok(strict)
    }

    fn parse_json_unique(&mut self) -> Result<bool> {
        let unique = self.consume_kw("WITH");
        if unique || self.consume_kw("WITHOUT") {
            self.expect_kw("UNIQUE")?;
            self.consume_kw("KEYS");
        }
        Ok(unique)
    }

    fn parse_json_returning(&mut self) -> Result<Option<SqlType>> {
        if !self.consume_kw("RETURNING") {
            return Ok(None);
        }
        let ty = self.parse_type()?;
        self.consume_json_format()?;
        Ok(Some(ty))
    }

    /// `PASSING value AS name, ..`; the values are added to `args`.
    fn parse_json_passing(&mut self, args: &mut Vec<Expr>) -> Result<Vec<String>> {
        if !self.consume_kw("PASSING") {
            return Ok(vec![]);
        }
        self.comma_list(|p| {
            args.push(p.parse_json_argument()?);
            p.expect_kw("AS")?;
            p.parse_label()
        })
    }

    /// The wrapper, and if quotes are kept.
    fn parse_json_shape(&mut self) -> Result<(Option<JsonWrapper>, Option<bool>)> {
        let mut wrapper = None;
        if self.consume_kw("WITHOUT") {
            wrapper = Some(JsonWrapper::Without);
        } else if self.consume_kw("WITH") {
            wrapper = Some(match self.consume_kw("CONDITIONAL") {
                true => JsonWrapper::Conditional,
                false => {
                    self.consume_kw("UNCONDITIONAL");
                    JsonWrapper::Always
                }
            });
        }
        if wrapper.is_some() {
            self.consume_kw("ARRAY");
            self.expect_kw("WRAPPER")?;
        }
        let keep = self.consume_kw("KEEP");
        if !keep && !self.consume_kw("OMIT") {
            return Ok((wrapper, None));
        }
        self.expect_kw("QUOTES")?;
        if self.consume_kws(&["ON", "SCALAR"]) {
            self.expect_kw("STRING")?;
        }
        if !keep && !matches!(wrapper, None | Some(JsonWrapper::Without)) {
            return Err(DovetailError::syntax("SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used"));
        }
        Ok((wrapper, Some(keep)))
    }

    /// `.. ON EMPTY` and `.. ON ERROR`
    fn parse_json_choices(&mut self, is_query: bool) -> Result<(JsonChoice, JsonChoice)> {
        let (mut on_empty, mut on_error) = (None, None);
        while on_error.is_none() {
            let start = self.position();
            let choice = if self.consume_kw("ERROR") {
                JsonChoice::Error
            } else if self.consume_kw("NULL") {
                JsonChoice::Null
            } else if self.consume_kw("DEFAULT") {
                JsonChoice::Default(self.parse_expr()?)
            } else if is_query && self.consume_kw("EMPTY") {
                match self.consume_kw("OBJECT") {
                    true => JsonChoice::Object,
                    false => {
                        self.consume_kw("ARRAY");
                        JsonChoice::Array
                    }
                }
            } else {
                break;
            };
            self.expect_kw("ON")?;
            if self.consume_kw("ERROR") {
                on_error = Some(choice);
            } else if self.consume_kw("EMPTY") {
                if on_empty.replace(choice).is_some() {
                    self.rewind(start);
                    return Err(self.unexpected());
                }
            } else {
                return Err(self.unexpected());
            }
        }
        Ok((on_empty.unwrap_or_default(), on_error.unwrap_or_default()))
    }

    fn parse_json_exists_choice(&mut self) -> Result<JsonChoice> {
        let choice = if self.consume_kw("ERROR") {
            JsonChoice::Error
        } else if self.consume_kw("TRUE") {
            JsonChoice::Bool(true)
        } else if self.consume_kw("FALSE") {
            JsonChoice::Bool(false)
        } else if self.consume_kw("UNKNOWN") {
            JsonChoice::Null
        } else {
            return Ok(JsonChoice::Bool(false));
        };
        self.expect_kw("ON")?;
        self.expect_kw("ERROR")?;
        Ok(choice)
    }

    fn parse_json_path(&mut self) -> Result<String> {
        match self.parse_expr()? {
            Expr::Literal(Literal::String(path)) => Ok(path),
            _ => Err(DovetailError::sql("0A000", "only string constants are supported in JSON_TABLE path specification")),
        }
    }

    // -----------------------------------------------------------------------------------------
    // JSON_TABLE
    // -----------------------------------------------------------------------------------------

    /// `JSON_TABLE(document, path .. COLUMNS (..))`. It becomes a query that takes the document apart with
    /// functions, where paths inside of others are joins.
    pub(super) fn parse_json_table(&mut self) -> Result<TableFactor> {
        self.advance();
        self.expect_token(Token::LParen)?;
        let document = json(JsonKind::Document, vec![self.parse_json_argument()?], None);
        self.expect_token(Token::Comma)?;
        let path = self.parse_json_path()?;
        let mut names = vec![];
        if self.consume_kw("AS") {
            names.push(self.expect_ident()?);
        }
        let mut variables = vec![];
        let given = self.parse_json_passing(&mut variables)?;
        let variables: Vec<Expr> = given.into_iter().zip(variables).flat_map(|(name, value)| [text(name), value]).collect();
        let columns = self.parse_json_columns(&mut names)?;
        let raises = self.consume_kw("ERROR");
        if raises || self.consume_kw("EMPTY") {
            if !raises {
                self.consume_kw("ARRAY");
            }
            self.expect_kw("ON")?;
            self.expect_kw("ERROR")?;
        }
        self.expect_token(Token::RParen)?;

        let variables = match variables.is_empty() {
            true => cast(text("{}"), SqlType::Jsonb),
            false => json(JsonKind::Object { strict: false, unique: false }, variables, Some(SqlType::Jsonb)),
        };
        let item = |expr, name: &str| SelectItem::Expr { expr, alias: Some(name.into()) };
        let query = SelectStmt { projection: vec![item(document, "document"), item(variables, "variables")], ..SelectStmt::default() };
        let alias = TableAlias { name: Some(DOCUMENT.into()), columns: vec![] };
        let from = TableFactor::Subquery { query: Box::new(query), alias, lateral: false };
        let mut count = 0;
        let (mut query, _) = level(columns, &path, column(DOCUMENT, "document"), raises, &mut count);
        let items = query.from.replace(from).expect("a table");
        query.joins.insert(0, join(JoinType::Cross, items, None));

        let mut alias = self.parse_table_alias(None)?;
        alias.name.get_or_insert_with(|| "json_table".into());
        Ok(TableFactor::Subquery { query: Box::new(query), alias, lateral: true })
    }

    /// `COLUMNS (..)`. `names` are those of all columns and paths so far.
    fn parse_json_columns(&mut self, names: &mut Vec<String>) -> Result<Vec<TableColumn>> {
        self.expect_kw("COLUMNS")?;
        self.expect_token(Token::LParen)?;
        let columns = self.nested(|p| p.comma_list(|p| p.parse_json_column(names)))?;
        self.expect_token(Token::RParen)?;
        if columns.iter().filter(|c| matches!(c, TableColumn::Ordinality(_))).count() > 1 {
            return Err(DovetailError::syntax("only one FOR ORDINALITY column is allowed"));
        }
        Ok(columns)
    }

    fn parse_json_column(&mut self, names: &mut Vec<String>) -> Result<TableColumn> {
        let mut add = |name: &str| {
            if names.iter().any(|n| n == name) {
                return Err(DovetailError::sql("42712", format!("duplicate JSON_TABLE column or path name: {name}")));
            }
            names.push(name.to_owned());
            Ok(())
        };
        if self.peek_kw("NESTED") && (self.peek_kw_at(1, "PATH") || matches!(self.peek_at(1), Token::String(_))) {
            self.advance();
            self.consume_kw("PATH");
            let path = self.parse_json_path()?;
            if self.consume_kw("AS") {
                add(&self.expect_ident()?)?;
            }
            // It becomes a query and a join with it, see `level`, which take about as long as two queries.
            let columns = self.inside_queries(2, |p| p.parse_json_columns(names))?;
            return Ok(TableColumn::Nested { path, columns });
        }
        let name = self.expect_ident()?;
        add(&name)?;
        if self.consume_kws(&["FOR", "ORDINALITY"]) {
            return Ok(TableColumn::Ordinality(name));
        }
        let ty = self.parse_type()?;
        let is_test = self.consume_kw("EXISTS");
        let is_formatted = !is_test && self.consume_json_format()?;
        let path = match self.consume_kw("PATH") {
            true => self.parse_json_path()?,
            false => format!("$.\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\"")),
        };
        // The variables are one object already.
        let names = vec![JsonExpr::ALL_VARIABLES.into()];
        let kind = if is_test {
            JsonKind::Exists { names, on_error: self.parse_json_exists_choice()? }
        } else {
            let (wrapper, quotes) = self.parse_json_shape()?;
            let is_document = matches!(ty, SqlType::Json | SqlType::Jsonb | SqlType::Array(_));
            let is_query = is_formatted || wrapper.is_some() || quotes.is_some() || is_document;
            let (on_empty, on_error) = self.parse_json_choices(is_query)?;
            match is_query {
                true => {
                    let wrapper = wrapper.unwrap_or_default();
                    JsonKind::Query { names, wrapper, omit_quotes: quotes == Some(false), on_empty, on_error }
                }
                false => JsonKind::Value { names, on_empty, on_error },
            }
        };
        Ok(TableColumn::Value { name, ty, path, kind })
    }
}

fn join(join_type: JoinType, right: TableFactor, on: Option<Expr>) -> JoinClause {
    JoinClause { join_type, natural: false, right, on, using_cols: vec![] }
}

/// The query for what `path` finds in `document`, and the names and types of its columns.
fn level(columns: Vec<TableColumn>, path: &str, document: Expr, raises: bool, count: &mut usize) -> (SelectStmt, Vec<(String, SqlType)>) {
    if stack::is_low() {
        return stack::grow(|| level(columns, path, document, raises, count));
    }
    *count += 1;
    let table = format!("{ITEMS}_{count}");
    let args = vec![document, text(path), column(DOCUMENT, "variables"), Expr::Literal(Literal::Bool(raises))];
    let from = TableFactor::Functions {
        calls: vec![(ITEMS.into(), args)],
        ordinality: true,
        alias: TableAlias { name: Some(table.clone()), columns: vec!["item".into(), "number".into()] },
        column_types: vec![],
    };
    let (own, inner): (Vec<_>, Vec<_>) = columns.into_iter().partition(TableColumn::has_name);
    let mut found = vec![];
    let mut projection = vec![];
    for one in own {
        let (name, ty, expr) = match one {
            TableColumn::Ordinality(name) => (name, SqlType::Int4, cast(column(&table, "number"), SqlType::Int4)),
            TableColumn::Value { name, ty, path, kind } => {
                let args = vec![column(&table, "item"), text(path), column(DOCUMENT, "variables")];
                (name, ty.clone(), json(kind, args, Some(ty)))
            }
            TableColumn::Nested { .. } => continue,
        };
        projection.push(SelectItem::Expr { expr, alias: Some(name.clone()) });
        found.push((name, ty));
    }
    // The rows of several inner paths come one after the other, each with NULL for the columns of the others.
    let mut parts = vec![];
    for one in inner {
        if let TableColumn::Nested { path, columns } = one {
            parts.push(level(columns, &path, column(&table, "item"), raises, count));
        }
    }
    let mut joins = vec![];
    if !parts.is_empty() {
        let all: Vec<Vec<(String, SqlType)>> = parts.iter().map(|part| part.1.clone()).collect();
        let nulls = |types: &[Vec<(String, SqlType)>]| {
            let null = |(name, ty): &(String, SqlType)| {
                SelectItem::Expr { expr: cast(Expr::Literal(Literal::Null), ty.clone()), alias: Some(name.clone()) }
            };
            types.iter().flatten().map(null).collect::<Vec<_>>()
        };
        let mut queries = parts.into_iter().enumerate().map(|(i, (mut query, _))| {
            query.projection.splice(0..0, nulls(&all[..i]));
            query.projection.extend(nulls(&all[i + 1..]));
            query
        });
        let mut query = queries.next().expect("a part");
        query.set_ops = queries.map(|right| SetOperation { op: SetOpKind::Union, all: true, right: Box::new(right) }).collect();
        let name = format!("{table}_inner");
        for (column_name, ty) in all.into_iter().flatten() {
            projection.push(SelectItem::Expr { expr: column(&name, &column_name), alias: Some(column_name.clone()) });
            found.push((column_name, ty));
        }
        let right = TableFactor::Subquery { query: Box::new(query), alias: TableAlias { name: Some(name), columns: vec![] }, lateral: true };
        joins.push(join(JoinType::Left, right, Some(Expr::Literal(Literal::Bool(true)))));
    }
    (SelectStmt { projection, from: Some(from), joins, ..SelectStmt::default() }, found)
}

impl TableFactor {
    /// If this was a `JSON_TABLE`.
    pub fn is_json_table(&self) -> bool {
        let TableFactor::Subquery { query, .. } = self else { return false };
        matches!(&query.from, Some(TableFactor::Subquery { alias, .. }) if alias.name.as_deref() == Some(DOCUMENT))
    }
}
