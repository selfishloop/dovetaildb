use dovetail_common::{DovetailError, Result, SqlType};

use super::{is_reserved, Parser};
use crate::keywords::is_keyword;
use crate::ast::*;
use crate::lexer::Token;

/// The names of types in the catalogs. That of an array begins with `_`.
const INTERNAL_NAMES: [&str; 30] = [
    "bool", "bytea", "name", "int8", "int2", "int2vector", "int4", "regproc", "text", "oid", "xid", "oidvector", "json", "float4", "float8",
    "aclitem", "bpchar", "varchar", "date", "time", "timestamp", "timestamptz", "interval", "numeric", "regclass", "regtype", "uuid",
    "jsonb", "regnamespace", "regrole",
];

/// How tightly operators bind, as in PostgreSQL.
mod level {
    pub const OR: u8 = 1;
    pub const AND: u8 = 2;
    pub const NOT: u8 = 3;
    pub const IS: u8 = 4;
    pub const COMPARE: u8 = 5;
    /// `BETWEEN`, `IN`, `LIKE`
    pub const RANGE: u8 = 6;
    /// All operators without a level of their own.
    pub const OTHER: u8 = 7;
    pub const ADD: u8 = 8;
    pub const MULTIPLY: u8 = 9;
    pub const POWER: u8 = 10;
    pub const AT: u8 = 11;
    pub const COLLATE: u8 = 12;
    pub const SIGN: u8 = 13;
    pub const POSTFIX: u8 = 14;
}

fn binary_op(op: &str) -> Option<(BinaryOp, u8)> {
    use BinaryOp::*;
    Some(match op {
        "=" => (Eq, level::COMPARE),
        "<>" => (Ne, level::COMPARE),
        "<" => (Lt, level::COMPARE),
        "<=" => (Le, level::COMPARE),
        ">" => (Gt, level::COMPARE),
        ">=" => (Ge, level::COMPARE),
        "+" => (Add, level::ADD),
        "-" => (Sub, level::ADD),
        "*" => (Mul, level::MULTIPLY),
        "/" => (Div, level::MULTIPLY),
        "%" => (Mod, level::MULTIPLY),
        "^" => (Pow, level::POWER),
        "||" => (Concat, level::OTHER),
        "->" => (JsonArrow, level::OTHER),
        "->>" => (JsonArrowText, level::OTHER),
        "#>" => (JsonHashArrow, level::OTHER),
        "#>>" => (JsonHashText, level::OTHER),
        "#-" => (JsonDeletePath, level::OTHER),
        "@>" => (JsonContains, level::OTHER),
        "<@" => (JsonContainedBy, level::OTHER),
        "?" => (JsonKeyExists, level::OTHER),
        "?|" => (JsonAnyKey, level::OTHER),
        "?&" => (JsonAllKeys, level::OTHER),
        "@?" => (JsonPathExists, level::OTHER),
        "@@" => (JsonPathMatch, level::OTHER),
        "~" => (RegexMatch, level::OTHER),
        "~*" => (RegexIMatch, level::OTHER),
        "!~" => (RegexNotMatch, level::OTHER),
        "!~*" => (RegexNotIMatch, level::OTHER),
        "&" => (BitAnd, level::OTHER),
        "|" => (BitOr, level::OTHER),
        "#" => (BitXor, level::OTHER),
        "<<" => (ShiftLeft, level::OTHER),
        ">>" => (ShiftRight, level::OTHER),
        "&&" => (Overlap, level::OTHER),
        "<->" => (Follows, level::OTHER),
        "^@" => (StartsWith, level::OTHER),
        _ => return None,
    })
}

fn binary(left: Expr, op: BinaryOp, right: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) }
}

pub(super) fn text(s: impl Into<String>) -> Expr {
    Expr::Literal(Literal::String(s.into()))
}

pub(super) fn cast(expr: Expr, ty: SqlType) -> Expr {
    Expr::Cast { expr: Box::new(expr), ty }
}

impl Parser {
    pub(super) fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_level(0)
    }

    pub(super) fn parse_expr_list(&mut self) -> Result<Vec<Expr>> {
        self.comma_list(|p| p.parse_expr())
    }

    /// An expression whose operators all bind tighter than `above`.
    fn parse_level(&mut self, above: u8) -> Result<Expr> {
        self.nested(|p| {
            let mut left = p.parse_prefix()?;
            let mut compared = 0;
            loop {
                let kind = if p.peek_kw("AND") { (BinaryOp::And, level::AND) } else { (BinaryOp::Or, level::OR) };
                if kind.1 > above && (kind.0 == BinaryOp::And || p.peek_kw("OR")) {
                    left = p.parse_logic(left, kind.0, kind.1)?;
                    compared = kind.1;
                    continue;
                }
                let (next, level) = p.parse_operator(left, above, compared)?;
                left = next;
                let Some(level) = level else { break };
                p.link()?;
                compared = level;
            }
            Ok(left)
        })
    }

    /// All that `AND` or `OR` connects to `left`. Programs write thousands of them, so they do not become
    /// a chain but a tree of the least height. The order stays the same.
    fn parse_logic(&mut self, left: Expr, op: BinaryOp, level: u8) -> Result<Expr> {
        let word = if op == BinaryOp::And { "AND" } else { "OR" };
        let mut items = vec![left];
        while self.consume_kw(word) {
            items.push(self.parse_level(level)?);
        }
        // Each round halves the number.
        while items.len() > 1 {
            self.link()?;
            let mut rest = items.into_iter();
            items = std::iter::from_fn(|| {
                let left = rest.next()?;
                Some(match rest.next() {
                    Some(right) => binary(left, op, right),
                    None => left,
                })
            })
            .collect();
        }
        Ok(items.remove(0))
    }

    /// Continues `left` with the operator that follows, if there is one that binds tighter than `above`. The
    /// comparison before it is in `before`, because `a < b < c` is not allowed.
    fn parse_operator(&mut self, left: Expr, above: u8, before: u8) -> Result<(Expr, Option<u8>)> {
        let word = match self.peek().clone() {
            Token::Op(op) => {
                if op.trim_matches(['!', '*']) == "~~" {
                    if level::RANGE <= above {
                        return Ok((left, None));
                    }
                    let like = self.parse_like(left, op.ends_with('*'), op.starts_with('!'))?;
                    return Ok((like, Some(level::RANGE)));
                }
                let Some((op, level)) = binary_op(op) else { return Ok((left, None)) };
                if level <= above {
                    return Ok((left, None));
                }
                if level == level::COMPARE && before == level::COMPARE {
                    return Err(self.unexpected());
                }
                self.advance();
                return Ok((self.parse_right(left, op, level)?, Some(level)));
            }
            Token::DoubleColon if level::POSTFIX > above => {
                self.advance();
                let ty = self.parse_type()?;
                return Ok((cast(left, ty), Some(level::POSTFIX)));
            }
            Token::LBracket if level::POSTFIX > above => {
                return Ok((self.parse_subscript(left)?, Some(level::POSTFIX)));
            }
            Token::Ident(word) => word.to_ascii_uppercase(),
            _ => return Ok((left, None)),
        };
        let (level, result) = match word.as_str() {
            "ISNULL" | "NOTNULL" if level::IS > above => {
                self.advance();
                (level::IS, Expr::IsNull { expr: Box::new(left), negated: word == "NOTNULL" })
            }
            "IS" if level::IS > above => {
                self.advance();
                (level::IS, self.parse_is(left)?)
            }
            "AT" if level::AT > above && self.peek_kw_at(1, "LOCAL") => {
                self.advance();
                self.advance();
                let zone = Expr::call("current_setting", vec![text("timezone")]);
                (level::AT, Expr::call("timezone", vec![zone, left]))
            }
            "AT" if level::AT > above && self.peek_kw_at(1, "TIME") => {
                self.advance();
                self.advance();
                self.expect_kw("ZONE")?;
                let zone = self.parse_level(level::AT)?;
                (level::AT, Expr::call("timezone", vec![zone, left]))
            }
            "COLLATE" if level::COLLATE > above => {
                self.advance();
                let collation = self.parse_qualified_name()?;
                (level::COLLATE, Expr::Collate { expr: Box::new(left), collation })
            }
            "OPERATOR" if level::OTHER > above && self.peek_at(1) == &Token::LParen => {
                self.advance();
                self.advance();
                while matches!(self.peek(), Token::Ident(_) | Token::Quoted(_)) {
                    self.advance();
                    self.expect_token(Token::Dot)?;
                }
                let op = match self.advance() {
                    Token::Op(op) => op,
                    _ => return Err(self.unexpected_before()),
                };
                self.expect_token(Token::RParen)?;
                let (op, _) = binary_op(op).ok_or_else(|| self.unexpected_before())?;
                (level::OTHER, self.parse_right(left, op, level::OTHER)?)
            }
            "OVERLAPS" if level::OTHER > above => {
                self.advance();
                let right = self.parse_level(level::OTHER)?;
                match (left, right) {
                    (Expr::Row(mut left), Expr::Row(right)) if left.len() == 2 && right.len() == 2 => {
                        left.extend(right);
                        (level::OTHER, Expr::call("overlaps", left))
                    }
                    _ => return Err(DovetailError::syntax("wrong number of parameters on side of OVERLAPS expression")),
                }
            }
            "NOT" | "IN" | "BETWEEN" | "LIKE" | "ILIKE" | "SIMILAR"
                if level::RANGE > above && (word != "SIMILAR" || self.peek_kw_at(1, "TO")) =>
            {
                let negated = word == "NOT";
                if negated {
                    let next = ["IN", "BETWEEN", "LIKE", "ILIKE", "SIMILAR"];
                    if !next.iter().any(|kw| self.peek_kw_at(1, kw)) {
                        return Ok((left, None));
                    }
                    self.advance();
                }
                if before == level::RANGE {
                    return Err(self.unexpected());
                }
                (level::RANGE, self.parse_range(left, negated)?)
            }
            _ => return Ok((left, None)),
        };
        Ok((result, Some(level)))
    }

    fn parse_right(&mut self, left: Expr, op: BinaryOp, level: u8) -> Result<Expr> {
        let quantified = self.peek_kw("ANY") || self.peek_kw("SOME") || self.peek_kw("ALL");
        if quantified && self.peek_at(1) == &Token::LParen {
            let all = self.peek_kw("ALL");
            self.advance();
            self.advance();
            let expr = Box::new(left);
            if self.at_query() {
                let subquery = Box::new(self.parse_select()?);
                self.expect_token(Token::RParen)?;
                return Ok(match (op, all) {
                    (BinaryOp::Eq, false) => Expr::InSubquery { expr, subquery, negated: false },
                    (BinaryOp::Ne, true) => Expr::InSubquery { expr, subquery, negated: true },
                    _ => Expr::QuantifiedSubquery { expr, op, subquery, all },
                });
            }
            let array = Box::new(self.parse_expr()?);
            self.expect_token(Token::RParen)?;
            return Ok(Expr::Quantified { expr, op, array, all });
        }
        Ok(binary(left, op, self.parse_level(level)?))
    }

    fn parse_normal_form(&mut self) -> Option<Expr> {
        ["NFC", "NFD", "NFKC", "NFKD"].into_iter().find(|form| self.consume_kw(form)).map(text)
    }

    fn parse_is(&mut self, left: Expr) -> Result<Expr> {
        let negated = self.consume_kw("NOT");
        let expr = Box::new(left);
        if self.consume_kw("NULL") {
            return Ok(Expr::IsNull { expr, negated });
        }
        if self.consume_kw("DISTINCT") {
            self.expect_kw("FROM")?;
            let op = if negated { BinaryOp::IsNotDistinct } else { BinaryOp::IsDistinct };
            return Ok(binary(*expr, op, self.parse_level(level::IS)?));
        }
        let form = if self.peek_kw("NORMALIZED") || self.peek_kw_at(1, "NORMALIZED") { self.parse_normal_form() } else { None };
        if self.consume_kw("NORMALIZED") {
            let test = Expr::call("is_normalized", [*expr].into_iter().chain(form).collect());
            return Ok(if negated { Expr::UnaryOp { op: UnaryOp::Not, expr: Box::new(test) } } else { test });
        }
        if self.consume_kw("JSON") {
            let kinds = ["VALUE", "OBJECT", "ARRAY", "SCALAR"];
            let kind = kinds.into_iter().find(|kind| self.consume_kw(kind)).unwrap_or("VALUE");
            let unique = self.consume_kw("WITH");
            if unique || self.consume_kw("WITHOUT") {
                self.expect_kw("UNIQUE")?;
                self.consume_kw("KEYS");
            }
            let options = Expr::Literal(Literal::Bool(unique));
            let test = Expr::call("__is_json", vec![*expr, text(kind.to_ascii_lowercase()), options]);
            return Ok(if negated { Expr::UnaryOp { op: UnaryOp::Not, expr: Box::new(test) } } else { test });
        }
        let value = if self.consume_kw("TRUE") {
            Some(true)
        } else if self.consume_kw("FALSE") {
            Some(false)
        } else if self.consume_kw("UNKNOWN") {
            None
        } else {
            return Err(self.unexpected());
        };
        Ok(Expr::IsBool { expr, value, negated })
    }

    /// `IN`, `BETWEEN`, `LIKE` and the like, after an optional `NOT`.
    fn parse_range(&mut self, left: Expr, negated: bool) -> Result<Expr> {
        if self.consume_kw("IN") {
            self.expect_token(Token::LParen)?;
            let expr = Box::new(left);
            let result = if self.at_query() {
                Expr::InSubquery { expr, subquery: Box::new(self.parse_select()?), negated }
            } else {
                Expr::InList { expr, list: self.parse_expr_list()?, negated }
            };
            self.expect_token(Token::RParen)?;
            return Ok(result);
        }
        if self.consume_kw("BETWEEN") {
            let symmetric = self.consume_kw("SYMMETRIC");
            if !symmetric {
                self.consume_kw("ASYMMETRIC");
            }
            let low = Box::new(self.parse_level(level::RANGE)?);
            self.expect_kw("AND")?;
            let high = Box::new(self.parse_level(level::RANGE)?);
            return Ok(Expr::Between { expr: Box::new(left), low, high, negated, symmetric });
        }
        if self.peek_kw("SIMILAR") {
            self.advance();
            self.expect_kw("TO")?;
            let pattern = self.parse_level(level::RANGE)?;
            let mut args = vec![left, pattern];
            if self.consume_kw("ESCAPE") {
                args.push(self.parse_level(level::RANGE)?);
            }
            let matches = Expr::call("__similar_to", args);
            return Ok(if negated { Expr::UnaryOp { op: UnaryOp::Not, expr: Box::new(matches) } } else { matches });
        }
        let case_insensitive = self.peek_kw("ILIKE");
        self.parse_like(left, case_insensitive, negated)
    }

    fn parse_like(&mut self, left: Expr, case_insensitive: bool, negated: bool) -> Result<Expr> {
        self.advance();
        if (self.peek_kw("ANY") || self.peek_kw("ALL")) && self.peek_at(1) == &Token::LParen {
            let op = match (case_insensitive, negated) {
                (false, false) => BinaryOp::Like,
                (false, true) => BinaryOp::NotLike,
                (true, false) => BinaryOp::ILike,
                (true, true) => BinaryOp::NotILike,
            };
            return self.parse_right(left, op, level::RANGE);
        }
        let pattern = Box::new(self.parse_level(level::RANGE)?);
        let escape = match self.consume_kw("ESCAPE") {
            true => Some(Box::new(self.parse_level(level::RANGE)?)),
            false => None,
        };
        Ok(Expr::Like { expr: Box::new(left), pattern, escape, negated, case_insensitive })
    }

    fn parse_subscript(&mut self, left: Expr) -> Result<Expr> {
        self.expect_token(Token::LBracket)?;
        let expr = Box::new(left);
        let low = match self.peek() {
            Token::Colon => None,
            _ => Some(Box::new(self.parse_expr()?)),
        };
        if self.consume_token(&Token::Colon) {
            let high = match self.peek() {
                Token::RBracket => None,
                _ => Some(Box::new(self.parse_expr()?)),
            };
            self.expect_token(Token::RBracket)?;
            return Ok(Expr::Slice { expr, low, high });
        }
        self.expect_token(Token::RBracket)?;
        Ok(Expr::Subscript { expr, index: low.unwrap() })
    }

    fn parse_prefix(&mut self) -> Result<Expr> {
        let (op, level) = match self.peek() {
            Token::Op("-") => (UnaryOp::Neg, level::SIGN),
            Token::Op("+") => (UnaryOp::Plus, level::SIGN),
            Token::Op("~") => (UnaryOp::BitNot, level::OTHER),
            Token::Op("@") => (UnaryOp::Abs, level::OTHER),
            Token::Op("|/") => (UnaryOp::Sqrt, level::OTHER),
            Token::Op("||/") => (UnaryOp::Cbrt, level::OTHER),
            Token::Op("!!") => (UnaryOp::QueryNot, level::OTHER),
            Token::Ident(word) if word.eq_ignore_ascii_case("NOT") => (UnaryOp::Not, level::NOT),
            _ => return self.parse_primary(),
        };
        self.advance();
        if op == UnaryOp::Neg {
            // The smallest integers have no positive counterpart, so the sign belongs to the number.
            if let Token::Number(n) = self.peek().clone() {
                if !matches!(self.peek_at(1), Token::DoubleColon | Token::Op("^")) {
                    self.advance();
                    return Ok(number(format!("-{n}")));
                }
            }
        }
        let expr = Box::new(self.parse_level(level - (op == UnaryOp::Not) as u8)?);
        Ok(Expr::UnaryOp { op, expr })
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        match self.peek().clone() {
            Token::Number(n) => {
                self.advance();
                Ok(number(n))
            }
            Token::String(s) => {
                self.advance();
                Ok(text(s))
            }
            Token::HexString(s) => {
                self.advance();
                Ok(cast(text(s), SqlType::Bytea))
            }
            Token::Param(n) => {
                self.advance();
                Ok(Expr::Param(n))
            }
            Token::LParen => self.parse_parenthesis(),
            Token::Quoted(_) => self.parse_name(),
            Token::Ident(word) => match self.parse_keyword_expr(&word.to_ascii_uppercase())? {
                Some(expr) => Ok(expr),
                None if is_reserved(&word) => Err(self.unexpected()),
                None => self.parse_name(),
            },
            _ => Err(self.unexpected()),
        }
    }

    /// `(expr)`, `(a, b)`, or a subquery, and `.field` after it.
    fn parse_parenthesis(&mut self) -> Result<Expr> {
        if self.at_query_after_parens() {
            self.expect_token(Token::LParen)?;
            let query = Box::new(self.parse_select()?);
            self.expect_token(Token::RParen)?;
            return Ok(Expr::ScalarSubquery(query));
        }
        self.expect_token(Token::LParen)?;
        let mut items = self.parse_expr_list()?;
        self.expect_token(Token::RParen)?;
        if items.len() > 1 {
            return Ok(Expr::Row(items));
        }
        let mut expr = items.remove(0);
        while self.peek() == &Token::Dot {
            self.advance();
            expr = Expr::Field { expr: Box::new(expr), name: self.parse_label()? };
        }
        Ok(expr)
    }

    /// `column`, `table.column`, `schema.table.column`, a function call, or `type 'literal'`.
    fn parse_name(&mut self) -> Result<Expr> {
        let start = self.position();
        let quoted = matches!(self.peek(), Token::Quoted(_));
        let mut parts = vec![self.parse_label()?];
        while self.peek() == &Token::Dot && self.peek_at(1) != &Token::Op("*") {
            self.advance();
            parts.push(self.parse_label()?);
        }
        if self.peek() == &Token::LParen {
            let name = parts.pop().unwrap();
            return self.parse_call(if quoted { name } else { name.to_ascii_lowercase() });
        }
        let is_literal = matches!(self.peek(), Token::String(_));
        if parts.len() == 1 && !quoted || is_literal {
            // `date '2024-01-01'`, `double precision '1.5'`
            let after = self.position();
            self.rewind(start);
            if let Ok(ty) = self.parse_type() {
                if let Token::String(s) = self.peek().clone() {
                    self.advance();
                    return Ok(cast(text(s), ty));
                }
            }
            // It was no type.
            self.rewind(start);
            self.pos = after;
        }
        let name = parts.pop().unwrap();
        Ok(Expr::Column { table: parts.pop(), name, at: At(self.position() - 1) })
    }

    /// Expressions that start with a keyword.
    fn parse_keyword_expr(&mut self, word: &str) -> Result<Option<Expr>> {
        let call_follows = self.peek_at(1) == &Token::LParen;
        // Functions that are written without parentheses.
        let constant = match word {
            "CURRENT_TIMESTAMP" => Some("now"),
            "CURRENT_DATE" => Some("current_date"),
            "CURRENT_TIME" => Some("current_time"),
            "LOCALTIME" => Some("localtime"),
            "LOCALTIMESTAMP" => Some("localtimestamp"),
            "CURRENT_USER" | "CURRENT_ROLE" | "USER" => Some("current_user"),
            "SESSION_USER" => Some("session_user"),
            "CURRENT_CATALOG" => Some("current_database"),
            "CURRENT_SCHEMA" if !call_follows => Some("current_schema"),
            _ => None,
        };
        if let Some(name) = constant {
            self.advance();
            let mut args = vec![];
            if self.consume_token(&Token::LParen) {
                args = self.parse_expr_list()?;
                self.expect_token(Token::RParen)?;
            }
            return Ok(Some(Expr::call(name, args)));
        }
        let literal = match word {
            "NULL" => Some(Literal::Null),
            "TRUE" => Some(Literal::Bool(true)),
            "FALSE" => Some(Literal::Bool(false)),
            _ => None,
        };
        if let Some(literal) = literal {
            self.advance();
            return Ok(Some(Expr::Literal(literal)));
        }
        match word {
            "DEFAULT" => {
                self.advance();
                return Ok(Some(Expr::Default));
            }
            "CASE" => return self.parse_case().map(Some),
            "INTERVAL" => {
                let start = self.position();
                self.advance();
                if self.consume_token(&Token::LParen) {
                    self.advance();
                    self.expect_token(Token::RParen)?;
                }
                if let Token::String(s) = self.peek().clone() {
                    self.advance();
                    let unit = self.parse_interval_unit()?;
                    return Ok(Some(cast(text(s + &unit), SqlType::Interval)));
                }
                self.rewind(start);
                return Ok(None);
            }
            "ARRAY" => {
                self.advance();
                if self.consume_token(&Token::LParen) {
                    let query = Box::new(self.parse_select()?);
                    self.expect_token(Token::RParen)?;
                    return Ok(Some(Expr::ArraySubquery(query)));
                }
                return self.parse_array_items().map(Some);
            }
            _ => {}
        }
        if !call_follows {
            return Ok(None);
        }
        let start = self.position();
        self.advance();
        self.advance();
        let expr = match word {
            "EXISTS" => Expr::Exists(Box::new(self.parse_select()?)),
            "CAST" => {
                let expr = self.parse_expr()?;
                self.expect_kw("AS")?;
                cast(expr, self.parse_type()?)
            }
            "ROW" => match self.peek() {
                Token::RParen => Expr::Row(vec![]),
                _ => Expr::Row(self.parse_expr_list()?),
            },
            "EXTRACT" => {
                const UNITS: [&str; 6] = ["year", "month", "day", "hour", "minute", "second"];
                let field = match self.advance() {
                    Token::Ident(s) if !UNITS.iter().any(|u| s.eq_ignore_ascii_case(u)) && is_keyword(&s) => {
                        return Err(self.unexpected_before());
                    }
                    Token::Ident(s) | Token::Quoted(s) | Token::String(s) => s.to_ascii_lowercase(),
                    _ => return Err(self.unexpected_before()),
                };
                self.expect_kw("FROM")?;
                Expr::call("extract", vec![text(field), self.parse_expr()?])
            }
            "POSITION" => {
                let part = self.parse_level(level::RANGE)?;
                self.expect_kw("IN")?;
                Expr::call("position", vec![self.parse_expr()?, part])
            }
            "OVERLAY" => {
                let mut args = vec![self.parse_expr()?];
                self.expect_kw("PLACING")?;
                args.push(self.parse_expr()?);
                self.expect_kw("FROM")?;
                args.push(self.parse_expr()?);
                if self.consume_kw("FOR") {
                    args.push(self.parse_expr()?);
                }
                Expr::call("overlay", args)
            }
            "SUBSTRING" => {
                let mut args = vec![self.parse_expr()?];
                if self.consume_kw("SIMILAR") {
                    args.push(self.parse_expr()?);
                    self.expect_kw("ESCAPE")?;
                    args.push(self.parse_expr()?);
                } else if self.consume_kw("FROM") {
                    args.push(self.parse_expr()?);
                    if self.consume_kw("FOR") {
                        args.push(self.parse_expr()?);
                    }
                } else if self.consume_kw("FOR") {
                    let count = self.parse_expr()?;
                    let from = self.consume_kw("FROM").then(|| self.parse_expr()).transpose()?;
                    args.extend([from.unwrap_or(Expr::Literal(Literal::Int(1))), count]);
                } else {
                    while self.consume_token(&Token::Comma) {
                        args.push(self.parse_expr()?);
                    }
                }
                Expr::call("substring", args)
            }
            "NORMALIZE" => {
                let mut args = vec![self.parse_expr()?];
                if self.consume_token(&Token::Comma) {
                    args.push(self.parse_normal_form().ok_or_else(|| self.unexpected())?);
                }
                Expr::call("normalize", args)
            }
            "TRIM" => {
                let name = if self.consume_kw("LEADING") {
                    "ltrim"
                } else if self.consume_kw("TRAILING") {
                    "rtrim"
                } else {
                    self.consume_kw("BOTH");
                    "btrim"
                };
                let mut args = if self.consume_kw("FROM") { vec![] } else { vec![self.parse_expr()?] };
                if args.is_empty() || self.consume_kw("FROM") {
                    let chars = args.pop();
                    args = self.parse_expr_list()?;
                    args.extend(chars);
                } else if self.consume_token(&Token::Comma) {
                    args.push(self.parse_expr()?);
                }
                Expr::call(name, args)
            }
            "JSON_ARRAYAGG" | "JSON_OBJECTAGG" => return self.parse_json_aggregate(word == "JSON_OBJECTAGG").map(Some),
            _ => match self.parse_json_call(word)? {
                Some(expr) => expr,
                None => {
                    self.rewind(start);
                    return Ok(None);
                }
            },
        };
        self.expect_token(Token::RParen)?;
        Ok(Some(expr))
    }

    /// `YEAR`, `DAY TO SECOND` and so on after an interval; returned as text to add to it.
    fn parse_interval_unit(&mut self) -> Result<String> {
        const UNITS: [&str; 6] = ["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND"];
        let Some(unit) = UNITS.iter().find(|u| self.peek_kw(u)) else { return Ok(String::new()) };
        self.advance();
        if self.peek_kw("TO") {
            return Err(DovetailError::unsupported("INTERVAL .. TO .."));
        }
        Ok(format!(" {}", unit.to_ascii_lowercase()))
    }

    /// `[a, b]` after `ARRAY`, whose items may be such lists without the word.
    fn parse_array_items(&mut self) -> Result<Expr> {
        self.expect_token(Token::LBracket)?;
        let mut items = vec![];
        if self.peek() != &Token::RBracket {
            items = self.comma_list(|p| match p.peek() {
                Token::LBracket => p.nested(|p| p.parse_array_items()),
                _ => p.parse_expr(),
            })?;
        }
        self.expect_token(Token::RBracket)?;
        Ok(Expr::Array(items))
    }

    fn parse_case(&mut self) -> Result<Expr> {
        self.advance();
        let operand = match self.peek_kw("WHEN") {
            true => None,
            false => Some(Box::new(self.parse_expr()?)),
        };
        let mut when_then = vec![];
        while self.consume_kw("WHEN") {
            let when = self.parse_expr()?;
            self.expect_kw("THEN")?;
            when_then.push((when, self.parse_expr()?));
        }
        if when_then.is_empty() {
            return Err(self.unexpected());
        }
        let else_expr = match self.consume_kw("ELSE") {
            true => Some(Box::new(self.parse_expr()?)),
            false => None,
        };
        self.expect_kw("END")?;
        Ok(Expr::Case { operand, when_then, else_expr })
    }

    /// An argument with its name in `name => value`.
    pub(super) fn parse_argument(&mut self) -> Result<(Option<String>, Expr)> {
        let mut name = None;
        if matches!(self.peek_at(1), Token::Op("=>" | ":=")) {
            if let Token::Ident(s) | Token::Quoted(s) = self.peek().clone() {
                self.advance();
                self.advance();
                name = Some(s);
            }
        }
        Ok((name, self.parse_expr()?))
    }

    /// The arguments of a call and everything that may follow them.
    fn parse_call(&mut self, name: String) -> Result<Expr> {
        self.expect_token(Token::LParen)?;
        let mut call = FunctionCall { name, ..FunctionCall::default() };
        if self.peek() == &Token::Op("*") {
            self.advance();
            call.star = true;
        } else if self.peek() == &Token::RParen {
            call.args = super::parameters::arrange(&call.name, vec![])?;
        } else {
            call.distinct = self.consume_kw("DISTINCT");
            if !call.distinct {
                self.consume_kw("ALL");
            }
            let mut args = vec![];
            loop {
                call.variadic = self.consume_kw("VARIADIC");
                args.push(self.parse_argument()?);
                if !self.consume_token(&Token::Comma) {
                    break;
                }
            }
            call.args = super::parameters::arrange(&call.name, args)?;
            if self.consume_kw("ORDER") {
                self.expect_kw("BY")?;
                call.order_by = self.parse_order_by_list()?;
            }
        }
        self.expect_token(Token::RParen)?;
        self.parse_call_end(&mut call)?;
        Ok(Expr::Function(Box::new(call)))
    }

    /// `WITHIN GROUP`, `FILTER` and `OVER` after a call.
    pub(super) fn parse_call_end(&mut self, call: &mut FunctionCall) -> Result<()> {
        if self.peek_kw("WITHIN") && self.peek_kw_at(1, "GROUP") {
            self.advance();
            self.advance();
            self.expect_token(Token::LParen)?;
            self.expect_kw("ORDER")?;
            self.expect_kw("BY")?;
            call.order_by = self.parse_order_by_list()?;
            call.within_group = true;
            self.expect_token(Token::RParen)?;
        }
        if self.peek_kw("FILTER") && self.peek_at(1) == &Token::LParen {
            self.advance();
            self.advance();
            self.expect_kw("WHERE")?;
            call.filter = Some(self.parse_expr()?);
            self.expect_token(Token::RParen)?;
        }
        if (self.peek_kw("RESPECT") || self.peek_kw("IGNORE")) && self.peek_kw_at(1, "NULLS") {
            return Err(DovetailError::unsupported("IGNORE NULLS"));
        }
        if self.consume_kw("OVER") {
            call.over = Some(match self.peek() {
                Token::LParen => self.parse_window_spec()?,
                _ => WindowSpec { base: Some(self.expect_ident()?), ..WindowSpec::default() },
            });
        }
        Ok(())
    }

    pub(super) fn parse_window_spec(&mut self) -> Result<WindowSpec> {
        self.expect_token(Token::LParen)?;
        let mut spec = WindowSpec::default();
        let clause = ["PARTITION", "ORDER", "ROWS", "RANGE", "GROUPS"].iter().any(|kw| self.peek_kw(kw));
        if !clause && self.peek() != &Token::RParen {
            spec.base = Some(self.expect_ident()?);
        }
        if self.consume_kw("PARTITION") {
            self.expect_kw("BY")?;
            spec.partition_by = self.parse_expr_list()?;
        }
        if self.consume_kw("ORDER") {
            self.expect_kw("BY")?;
            spec.order_by = self.parse_order_by_list()?;
        }
        let units = if self.consume_kw("ROWS") {
            Some(FrameUnits::Rows)
        } else if self.consume_kw("RANGE") {
            Some(FrameUnits::Range)
        } else if self.consume_kw("GROUPS") {
            Some(FrameUnits::Groups)
        } else {
            None
        };
        if let Some(units) = units {
            let between = self.consume_kw("BETWEEN");
            let start = self.parse_frame_bound()?;
            let end = if between {
                self.expect_kw("AND")?;
                self.parse_frame_bound()?
            } else {
                WindowFrameBound::CurrentRow
            };
            let mut exclude = FrameExclude::Nothing;
            if self.consume_kw("EXCLUDE") {
                if self.consume_kw("CURRENT") {
                    self.expect_kw("ROW")?;
                    exclude = FrameExclude::CurrentRow;
                } else if self.consume_kw("GROUP") {
                    exclude = FrameExclude::Group;
                } else if self.consume_kw("TIES") {
                    exclude = FrameExclude::Ties;
                } else {
                    self.expect_kw("NO")?;
                    self.expect_kw("OTHERS")?;
                }
            }
            spec.frame = Some(WindowFrame { units, start, end, exclude });
        }
        self.expect_token(Token::RParen)?;
        Ok(spec)
    }

    fn parse_frame_bound(&mut self) -> Result<WindowFrameBound> {
        if self.consume_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(WindowFrameBound::CurrentRow);
        }
        let offset = match self.consume_kw("UNBOUNDED") {
            true => None,
            false => Some(self.parse_expr()?),
        };
        let preceding = self.consume_kw("PRECEDING");
        if !preceding {
            self.expect_kw("FOLLOWING")?;
        }
        Ok(match (offset, preceding) {
            (None, true) => WindowFrameBound::UnboundedPreceding,
            (None, false) => WindowFrameBound::UnboundedFollowing,
            (Some(n), true) => WindowFrameBound::Preceding(n),
            (Some(n), false) => WindowFrameBound::Following(n),
        })
    }

    /// A type name with its arguments and `[]`.
    pub(super) fn parse_type(&mut self) -> Result<SqlType> {
        let start = self.position();
        let mut quoted = matches!(self.peek(), Token::Quoted(_));
        if matches!(self.peek(), Token::Ident(word) if super::is_reserved(word)) {
            return Err(self.unexpected());
        }
        let mut name = self.parse_label()?;
        let mut schema = None;
        if self.peek() == &Token::Dot {
            self.advance();
            quoted = matches!(self.peek(), Token::Quoted(_));
            schema = Some(std::mem::replace(&mut name, self.parse_label()?)).filter(|s| s != "pg_catalog");
        }
        let is_known = schema.is_none() && !name.contains(|c: char| c.is_ascii_uppercase());
        let mut ty = match if is_known { name.as_str() } else { "" } {
            // The type of one byte that the catalogs use.
            "char" if quoted => SqlType::InternalChar,
            "double" if self.consume_kw("PRECISION") => SqlType::Float8,
            "character" | "char" if self.consume_kw("VARYING") => SqlType::Varchar(None),
            "national" => {
                self.advance();
                match self.consume_kw("VARYING") {
                    true => SqlType::Varchar(None),
                    false => SqlType::Char(None),
                }
            }
            "serial" | "serial4" => SqlType::Int4,
            "bigserial" | "serial8" => SqlType::Int8,
            "smallserial" | "serial2" => SqlType::Int2,
            "_char" => SqlType::Array(Box::new(SqlType::InternalChar)),
            // Array types by their own names
            lower if lower.strip_prefix('_').is_some_and(|item| INTERNAL_NAMES.contains(&item)) => {
                SqlType::from_name(&lower[1..]).map(|item| SqlType::Array(Box::new(item))).ok_or_else(|| self.unexpected_before())?
            }
            lower => SqlType::from_name(lower).unwrap_or_else(|| {
                let full = schema.map_or(name.clone(), |schema| format!("{schema}.{name}"));
                self.named_types.push((start, self.pos, full.clone()));
                SqlType::Named(full)
            }),
        };
        let mut args = vec![];
        if self.peek() == &Token::LParen {
            self.advance();
            args = self.comma_list(|p| match p.advance() {
                Token::Number(n) => n.parse::<u32>().map_err(|_| p.unexpected_before()),
                _ => Err(p.unexpected_before()),
            })?;
            self.expect_token(Token::RParen)?;
        }
        if matches!(ty, SqlType::Time(_) | SqlType::Timestamp(_)) {
            let zone = self.peek_kw("WITH") && self.peek_kw_at(1, "TIME");
            if zone || (self.peek_kw("WITHOUT") && self.peek_kw_at(1, "TIME")) {
                self.advance();
                self.advance();
                self.expect_kw("ZONE")?;
            }
            ty = match ty {
                SqlType::Time(_) if zone => return Err(DovetailError::unsupported("TIME WITH TIME ZONE")),
                SqlType::Timestamp(_) if zone => SqlType::TimestampTz(None),
                ty => ty,
            };
        }
        if !name.eq_ignore_ascii_case("bpchar") || !args.is_empty() {
            ty = with_arguments(ty, &args)?;
        }
        if self.peek_kw("ARRAY") {
            self.advance();
            ty = SqlType::Array(Box::new(ty));
        }
        let mut dimensions = 0;
        while self.peek() == &Token::LBracket {
            self.advance();
            if matches!(self.peek(), Token::Number(_)) {
                self.advance();
            }
            self.expect_token(Token::RBracket)?;
            dimensions += 1;
        }
        // An array of any number of dimensions has the same type.
        Ok(if dimensions > 0 && ty.item().is_none() { SqlType::Array(Box::new(ty)) } else { ty })
    }
}

fn with_arguments(ty: SqlType, args: &[u32]) -> Result<SqlType> {
    let invalid = |what: String| Err(DovetailError::sql("22023", what));
    let digits = || Some(args[0].min(6) as u8);
    Ok(match (ty, args.len()) {
        // `char` is `char(1)`.
        (SqlType::Char(_), 0) => SqlType::Char(Some(1)),
        (ty, 0) => ty,
        (SqlType::Char(_) | SqlType::Varchar(_), 1) if args[0] == 0 => {
            return invalid("length for type character must be at least 1".into());
        }
        (SqlType::Char(_) | SqlType::Varchar(_), 1) if args[0] > 10_485_760 => {
            return invalid("length for type character cannot exceed 10485760".into());
        }
        (SqlType::Char(_), 1) => SqlType::Char(Some(args[0])),
        (SqlType::Varchar(_), 1) => SqlType::Varchar(Some(args[0])),
        (SqlType::Numeric(_), 1 | 2) => {
            let scale = args.get(1).copied().unwrap_or(0);
            if args[0] == 0 || args[0] > 1000 {
                return invalid(format!("NUMERIC precision {} must be between 1 and 1000", args[0]));
            }
            if scale > 1000 {
                return invalid(format!("NUMERIC scale {scale} must be between -1000 and 1000"));
            }
            SqlType::Numeric(Some((args[0] as u16, scale as i16)))
        }
        (SqlType::Time(_), 1) => SqlType::Time(digits()),
        (SqlType::Timestamp(_), 1) => SqlType::Timestamp(digits()),
        (SqlType::TimestampTz(_), 1) => SqlType::TimestampTz(digits()),
        (SqlType::Float8, 1) if args[0] <= 24 => SqlType::Float4,
        (SqlType::Float8, 1) if args[0] <= 53 => SqlType::Float8,
        (SqlType::Interval, 1) => SqlType::Interval,
        (ty, _) => return Err(DovetailError::syntax(format!("type modifier is not allowed for type \"{ty}\""))),
    })
}

fn number(n: String) -> Expr {
    Expr::Literal(match n.parse::<i64>() {
        Ok(i) => Literal::Int(i),
        Err(_) => Literal::Number(n),
    })
}
