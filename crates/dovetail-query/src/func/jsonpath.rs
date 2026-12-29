//! The path language of SQL/JSON: `$.a[*] ? (@.b > 1)`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use dovetail_common::{hash::FastState, stack, Decimal, DovetailError, Result, SqlType, Value};
use dovetail_json::{
    build_bool, build_null, build_number, build_object, build_string, parse_json_to_djb, DjbRef, DjbTag, JsonKeyDict,
};

use super::moment::{Kind, Moment};
pub use super::moment::SessionClock;
use crate::cast::{apply_modifier, parse_plain};
use crate::regex;
use crate::value::{compare_json, json_number};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

impl Op {
    fn holds(self, order: Ordering) -> bool {
        match self {
            Op::Eq => order.is_eq(),
            Op::Ne => order.is_ne(),
            Op::Lt => order.is_lt(),
            Op::Le => order.is_le(),
            Op::Gt => order.is_gt(),
            _ => order.is_ge(),
        }
    }

    fn sign(self) -> &'static str {
        match self {
            Op::Eq => "==",
            Op::Ne => "!=",
            Op::Lt => "<",
            Op::Le => "<=",
            Op::Gt => ">",
            Op::Ge => ">=",
            Op::Add => "+",
            Op::Sub => "-",
            Op::Mul => "*",
            Op::Div => "/",
            Op::Mod => "%",
        }
    }
}

#[derive(Debug)]
enum Node {
    Root,
    Current,
    Last,
    Variable(String),
    Literal(Vec<u8>),
    Step(Box<Node>, Step),
    Neg(Box<Node>),
    Plus(Box<Node>),
    Arithmetic(Op, Box<Node>, Box<Node>),
    // The rest are conditions.
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Not(Box<Node>),
    Compare(Op, Box<Node>, Box<Node>),
    LikeRegex { of: Box<Node>, pattern: String, flags: String, own: String },
    StartsWith(Box<Node>, Box<Node>),
    Exists(Box<Node>),
    IsUnknown(Box<Node>),
}

impl Node {
    fn is_condition(&self) -> bool {
        use Node::*;
        matches!(
            self,
            And(..) | Or(..) | Not(_) | Compare(..) | LikeRegex { .. } | StartsWith(..) | Exists(_) | IsUnknown(_)
        )
    }
}

#[derive(Debug)]
enum Step {
    Key(String),
    AnyKey,
    /// `.**{first to last}`
    Deep(u32, u32),
    AnyItem,
    Items(Vec<(Node, Option<Node>)>),
    Filter(Box<Node>),
    Method(Method),
}

#[derive(Debug)]
struct Method {
    name: String,
    /// Such as those of `.decimal(5, 2)`.
    numbers: Vec<Decimal>,
    /// The format for `.datetime()`.
    format: Option<String>,
}

pub struct Path {
    strict: bool,
    node: Node,
}

/// How deep a path may be nested.
const MAX_DEPTH: usize = 200;
/// How many links its chains may have: `1 + 1 + 1`, `$.a.b.c`.
const MAX_LINKS: usize = 5000;

// ---------------------------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Text(String),
    Number(String),
    Variable(String),
    Symbol(&'static str),
    End,
}

const SYMBOLS: [&str; 28] = [
    "**", "==", "!=", "<>", "<=", ">=", "&&", "||", "=", "<", ">", "!", "+", "-", "*", "/", "%", "(", ")", "[", "]", "{",
    "}", ".", ",", "?", "@", "$",
];

fn syntax_error(path: &str, near: &str) -> DovetailError {
    let place = if near.is_empty() { "at end".to_owned() } else { format!("at or near \"{near}\"") };
    DovetailError::sql("42601", format!("syntax error {place} of jsonpath input \"{path}\""))
}

fn lex(path: &str) -> Result<Vec<Token>> {
    let is_word = |c: char| !c.is_whitespace() && !"?%$.[]{}()|&!=<>@#,*:-+/\"".contains(c);
    let mut tokens = vec![];
    let mut rest = path.trim_start();
    // Gives the text of the quoted string at the start and its length.
    let quoted = |s: &str| -> Result<(String, usize)> {
        let mut escaped = false;
        let end = s[1..].char_indices().find(|(_, c)| {
            let ends = *c == '"' && !escaped;
            escaped = *c == '\\' && !escaped;
            ends
        });
        let end = end.map(|(i, _)| i + 2).ok_or_else(|| syntax_error(path, ""))?;
        let value = parse_json_to_djb(&s[..end], &JsonKeyDict::new()).map_err(|_| syntax_error(path, &s[..end]))?;
        Ok((DjbRef::new(&value)?.as_str().unwrap_or_default().to_owned(), end))
    };
    // Gives the word at the start, in which `\u0061` and the like may stand, and its length.
    let word = |s: &str| -> Result<(String, usize)> {
        let mut escaped = false;
        let end = s.find(|c: char| {
            let ends = !escaped && !is_word(c);
            escaped = c == '\\' && !escaped;
            ends
        });
        let end = end.unwrap_or(s.len());
        if !s[..end].contains('\\') {
            return Ok((s[..end].to_owned(), end));
        }
        let value = parse_json_to_djb(&format!("\"{}\"", &s[..end]), &JsonKeyDict::new());
        let value = value.map_err(|_| syntax_error(path, &s[..end]))?;
        Ok((DjbRef::new(&value)?.as_str().unwrap_or_default().to_owned(), end))
    };
    while let Some(c) = rest.chars().next() {
        if let Some(comment) = rest.strip_prefix("/*") {
            let end = comment.find("*/").ok_or_else(|| syntax_error(path, ""))?;
            rest = comment[end + 2..].trim_start();
            continue;
        }
        let next = rest[c.len_utf8()..].chars().next();
        let length = if c == '"' {
            let (text, end) = quoted(rest)?;
            tokens.push(Token::Text(text));
            end
        } else if c == '$' && next == Some('"') {
            let (text, end) = quoted(&rest[1..])?;
            tokens.push(Token::Variable(text));
            end + 1
        } else if c == '$' && next.is_some_and(is_word) {
            let (name, end) = word(&rest[1..])?;
            tokens.push(Token::Variable(name));
            end + 1
        } else if c.is_ascii_digit() || (c == '.' && next.is_some_and(|n| n.is_ascii_digit())) {
            let mut end = 0;
            let bytes = rest.as_bytes();
            while end < bytes.len() {
                let exponent = end > 0 && matches!(bytes[end - 1], b'e' | b'E') && matches!(bytes[end], b'+' | b'-');
                if !(bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'.' | b'_') || exponent) {
                    break;
                }
                end += 1;
            }
            tokens.push(Token::Number(rest[..end].into()));
            end
        } else if is_word(c) {
            let (name, end) = word(rest)?;
            tokens.push(Token::Word(name));
            end
        } else {
            let symbol = SYMBOLS.into_iter().find(|s| rest.starts_with(s)).ok_or_else(|| syntax_error(path, &c.to_string()))?;
            tokens.push(Token::Symbol(symbol));
            symbol.len()
        };
        rest = rest[length..].trim_start();
    }
    Ok(tokens)
}

/// The digits of a number: `1_000`, `0x1F`, `.5` and `5.` are allowed, but not `01`.
fn read_number(text: &str) -> Option<Decimal> {
    let grouped = |digits: &str| !digits.starts_with('_') && !digits.ends_with('_') && !digits.contains("__");
    let bytes = text.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'0' && bytes[1].is_ascii_alphabetic() && !matches!(bytes[1], b'e' | b'E') {
        let radix = match bytes[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => return None,
        };
        let digits = text[2..].strip_prefix('_').unwrap_or(&text[2..]);
        if !grouped(digits) {
            return None;
        }
        let base = Decimal::from_i64(radix as i64);
        return digits.chars().filter(|c| *c != '_').try_fold(Decimal::from_i64(0), |n, c| {
            n.checked_mul(&base).ok()?.checked_add(&Decimal::from_i64(c.to_digit(radix)? as i64)).ok()
        });
    }
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent.strip_prefix(['+', '-']).unwrap_or(exponent))),
        None => (text, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let valid = |digits: &str| digits.bytes().all(|b| b.is_ascii_digit() || b == b'_') && grouped(digits);
    let leading_zero = whole.len() > 1 && whole.starts_with('0');
    if !valid(whole) || !valid(fraction) || leading_zero || exponent.is_some_and(|e| e.is_empty() || !valid(e)) {
        return None;
    }
    Decimal::parse_str(&text.replace('_', "")).ok()
}

struct Parser<'a> {
    path: &'a str,
    tokens: Vec<Token>,
    at: usize,
    depth: usize,
    links: usize,
    /// How many filters are around, which give `@` a meaning.
    filters: usize,
    /// Inside of `[..]`, where `last` has a meaning.
    in_subscript: bool,
}

impl Parser<'_> {
    fn peek(&self) -> &Token {
        self.tokens.get(self.at).unwrap_or(&Token::End)
    }

    fn next(&mut self) -> Token {
        let token = self.peek().clone();
        self.at += 1;
        token
    }

    fn eat(&mut self, symbol: &str) -> bool {
        let found = matches!(self.peek(), Token::Symbol(s) if *s == symbol);
        self.at += found as usize;
        found
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let found = matches!(self.peek(), Token::Word(w) if w.eq_ignore_ascii_case(word));
        self.at += found as usize;
        found
    }

    fn error(&self) -> DovetailError {
        let near = match self.peek() {
            Token::Word(s) | Token::Text(s) | Token::Number(s) | Token::Variable(s) => s.clone(),
            Token::Symbol(s) => (*s).to_owned(),
            Token::End => String::new(),
        };
        syntax_error(self.path, &near)
    }

    fn expect(&mut self, symbol: &str) -> Result<()> {
        if self.eat(symbol) { Ok(()) } else { Err(self.error()) }
    }

    fn link(&mut self) -> Result<()> {
        self.links += 1;
        if self.links > MAX_LINKS {
            return Err(DovetailError::sql("54001", "jsonpath is too long"));
        }
        Ok(())
    }

    fn condition(&self, node: Node) -> Result<Box<Node>> {
        if node.is_condition() { Ok(Box::new(node)) } else { Err(self.error()) }
    }

    fn value(&self, node: Node) -> Result<Box<Node>> {
        if node.is_condition() { Err(self.error()) } else { Ok(Box::new(node)) }
    }

    fn parse_or(&mut self) -> Result<Node> {
        if stack::is_low() {
            return stack::grow(|| self.parse_or());
        }
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(DovetailError::sql("54001", "jsonpath is nested too deeply"));
        }
        let mut left = self.parse_and()?;
        while self.eat("||") {
            self.link()?;
            let right = self.parse_and()?;
            left = Node::Or(self.condition(left)?, self.condition(right)?);
        }
        self.depth -= 1;
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Node> {
        let mut left = self.parse_comparison()?;
        while self.eat("&&") {
            self.link()?;
            let right = self.parse_comparison()?;
            left = Node::And(self.condition(left)?, self.condition(right)?);
        }
        Ok(left)
    }

    fn parse_comparison(&mut self) -> Result<Node> {
        if self.eat("!") {
            // Only something in parentheses or `exists (..)` can follow.
            if !matches!(self.peek(), Token::Symbol("("))
                && !matches!(self.peek(), Token::Word(w) if w.eq_ignore_ascii_case("exists"))
            {
                return Err(self.error());
            }
            let inner = self.parse_primary()?;
            return Ok(Node::Not(self.condition(inner)?));
        }
        let left = self.parse_sum()?;
        let op = match self.peek() {
            Token::Symbol("==" | "=") => Op::Eq,
            Token::Symbol("!=" | "<>") => Op::Ne,
            Token::Symbol("<") => Op::Lt,
            Token::Symbol("<=") => Op::Le,
            Token::Symbol(">") => Op::Gt,
            Token::Symbol(">=") => Op::Ge,
            Token::Word(w) if w.eq_ignore_ascii_case("like_regex") => {
                self.at += 1;
                let Token::Text(pattern) = self.next() else { return Err(self.error()) };
                let mut flags = String::new();
                if self.eat_word("flag") {
                    let Token::Text(given) = self.next() else { return Err(self.error()) };
                    flags = given;
                }
                if let Some(c) = flags.chars().find(|c| !"ismxq".contains(*c)) {
                    let message = format!("unrecognized flag character \"{c}\" in LIKE_REGEX predicate");
                    return Err(DovetailError::sql("42601", message));
                }
                if flags.contains('x') && !flags.contains('q') {
                    let message = "XQuery \"x\" flag (expanded regular expressions) is not implemented";
                    return Err(DovetailError::sql("0A000", message));
                }
                // Without `s` a dot does not match the end of a line, with `m` lines have ends of their own.
                let mut own = String::new();
                own.extend(flags.chars().filter(|c| matches!(c, 'i' | 'q')));
                match (flags.contains('s'), flags.contains('m')) {
                    _ if flags.contains('q') => {}
                    (false, false) => own.push('p'),
                    (false, true) => own.push('n'),
                    (true, true) => own.push('w'),
                    (true, false) => {}
                }
                regex::cached(&pattern, &own)?;
                let flags = "ismxq".chars().filter(|c| flags.contains(*c)).collect();
                return Ok(Node::LikeRegex { of: self.value(left)?, pattern, flags, own });
            }
            Token::Word(w) if w.eq_ignore_ascii_case("starts") => {
                self.at += 1;
                if !self.eat_word("with") {
                    return Err(self.error());
                }
                let start = match self.next() {
                    Token::Text(s) => Node::Literal(build_string(&s)),
                    Token::Variable(name) => Node::Variable(name),
                    _ => return Err(self.error()),
                };
                return Ok(Node::StartsWith(self.value(left)?, Box::new(start)));
            }
            _ => return Ok(left),
        };
        self.at += 1;
        let right = self.parse_sum()?;
        Ok(Node::Compare(op, self.value(left)?, self.value(right)?))
    }

    fn parse_sum(&mut self) -> Result<Node> {
        let mut left = self.parse_product()?;
        loop {
            let op = match self.peek() {
                Token::Symbol("+") => Op::Add,
                Token::Symbol("-") => Op::Sub,
                _ => return Ok(left),
            };
            self.at += 1;
            self.link()?;
            let right = self.parse_product()?;
            left = Node::Arithmetic(op, self.value(left)?, self.value(right)?);
        }
    }

    fn parse_product(&mut self) -> Result<Node> {
        let mut left = self.parse_sign()?;
        loop {
            let op = match self.peek() {
                Token::Symbol("*") => Op::Mul,
                Token::Symbol("/") => Op::Div,
                Token::Symbol("%") => Op::Mod,
                _ => return Ok(left),
            };
            self.at += 1;
            self.link()?;
            let right = self.parse_sign()?;
            left = Node::Arithmetic(op, self.value(left)?, self.value(right)?);
        }
    }

    fn parse_sign(&mut self) -> Result<Node> {
        let mut signs = vec![];
        while let Token::Symbol(sign @ ("-" | "+")) = self.peek() {
            signs.push(*sign);
            self.at += 1;
        }
        let mut node = self.parse_accessors()?;
        if signs.len() > MAX_DEPTH {
            return Err(self.error());
        }
        for sign in signs.into_iter().rev() {
            let inner = self.value(node)?;
            node = match (*inner, sign) {
                (Node::Literal(value), sign) if DjbRef::new(&value)?.type_name() == "number" => match sign {
                    "-" => Node::Literal(negated(&value)?),
                    _ => Node::Literal(value),
                },
                (inner, "-") => Node::Neg(Box::new(inner)),
                (inner, _) => Node::Plus(Box::new(inner)),
            };
        }
        Ok(node)
    }

    fn parse_primary(&mut self) -> Result<Node> {
        let at = self.at;
        Ok(match self.next() {
            Token::Symbol("$") => Node::Root,
            Token::Symbol("@") => {
                if self.filters == 0 {
                    return Err(error("42601", "@ is not allowed in root expressions"));
                }
                Node::Current
            }
            Token::Variable(name) => Node::Variable(name),
            Token::Text(s) => Node::Literal(build_string(&s)),
            Token::Number(n) => {
                let number = read_number(&n).ok_or_else(|| syntax_error(self.path, &n))?;
                Node::Literal(build_number(&number.to_string())?)
            }
            Token::Word(w) if w == "null" => Node::Literal(build_null()),
            Token::Word(w) if w == "true" || w == "false" => Node::Literal(build_bool(w == "true")),
            Token::Word(w) if w.eq_ignore_ascii_case("last") => {
                if !self.in_subscript {
                    return Err(error("42601", "LAST is allowed only in array subscripts"));
                }
                Node::Last
            }
            Token::Word(w) if w.eq_ignore_ascii_case("exists") => {
                self.expect("(")?;
                let inner = self.parse_or()?;
                self.expect(")")?;
                Node::Exists(self.value(inner)?)
            }
            Token::Symbol("(") => {
                let inner = self.parse_or()?;
                self.expect(")")?;
                if inner.is_condition() && self.eat_word("is") {
                    if !self.eat_word("unknown") {
                        return Err(self.error());
                    }
                    return Ok(Node::IsUnknown(Box::new(inner)));
                }
                inner
            }
            _ => {
                self.at = at;
                return Err(self.error());
            }
        })
    }

    fn parse_accessors(&mut self) -> Result<Node> {
        let mut node = self.parse_primary()?;
        loop {
            let step = if self.eat(".") {
                if self.eat("**") {
                    let (mut first, mut last) = (0, u32::MAX);
                    if self.eat("{") {
                        first = self.parse_level()?;
                        last = if self.eat_word("to") { self.parse_level()? } else { first };
                        self.expect("}")?;
                    }
                    Step::Deep(first, last)
                } else if self.eat("*") {
                    Step::AnyKey
                } else {
                    match self.next() {
                        Token::Text(key) => Step::Key(key),
                        Token::Word(name) if self.eat("(") => Step::Method(self.parse_method(name)?),
                        Token::Word(key) => Step::Key(key),
                        _ => {
                            self.at -= 1;
                            return Err(self.error());
                        }
                    }
                }
            } else if self.eat("[") {
                if self.eat("*") {
                    self.expect("]")?;
                    Step::AnyItem
                } else {
                    let mut items = vec![];
                    let outside = std::mem::replace(&mut self.in_subscript, true);
                    loop {
                        let first = self.parse_sum()?;
                        let last = if self.eat_word("to") { Some(self.parse_sum()?) } else { None };
                        items.push((first, last));
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.expect("]")?;
                    self.in_subscript = outside;
                    Step::Items(items)
                }
            } else if self.eat("?") {
                self.expect("(")?;
                self.filters += 1;
                let inner = self.parse_or()?;
                self.filters -= 1;
                let condition = self.condition(inner)?;
                self.expect(")")?;
                Step::Filter(condition)
            } else {
                return Ok(node);
            };
            self.link()?;
            node = Node::Step(Box::new(node), step);
        }
    }

    /// The rest of a method after its name and `(`.
    fn parse_method(&mut self, name: String) -> Result<Method> {
        let name = name.to_ascii_lowercase();
        if !METHODS.contains(&name.as_str()) {
            return Err(syntax_error(self.path, &name));
        }
        let (mut numbers, mut format) = (vec![], None);
        let most = match name.as_str() {
            "decimal" => 2,
            "time" | "time_tz" | "timestamp" | "timestamp_tz" => 1,
            _ => 0,
        };
        if name == "datetime" {
            if let Token::Text(given) = self.peek() {
                format = Some(given.clone());
                self.at += 1;
            }
        } else if most > 0 && !matches!(self.peek(), Token::Symbol(")")) {
            loop {
                let negative = name == "decimal" && self.eat("-");
                let _ = !negative && name == "decimal" && self.eat("+");
                let Token::Number(digits) = self.next() else { return Err(self.error()) };
                let n = read_number(&digits).filter(|n| n.scale() == 0).ok_or_else(|| syntax_error(self.path, &digits))?;
                numbers.push(if negative { n.neg() } else { n });
                if numbers.len() == most || !self.eat(",") {
                    break;
                }
            }
        }
        self.expect(")")?;
        Ok(Method { name, numbers, format })
    }

    fn parse_level(&mut self) -> Result<u32> {
        match self.next() {
            Token::Number(n) => n.parse().map_err(|_| self.error()),
            Token::Word(w) if w.eq_ignore_ascii_case("last") => Ok(u32::MAX),
            _ => Err(self.error()),
        }
    }
}

const METHODS: [&str; 19] = [
    "type", "size", "double", "ceiling", "floor", "abs", "keyvalue", "number", "integer", "bigint", "decimal", "boolean",
    "string", "datetime", "date", "time", "time_tz", "timestamp", "timestamp_tz",
];

fn negated(number: &[u8]) -> Result<Vec<u8>> {
    let digits = DjbRef::new(number)?.number_text().unwrap_or_default();
    build_number(&Decimal::parse_str(&digits)?.neg().to_string())
}

// ---------------------------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------------------------

/// Writes a path as PostgreSQL shows it.
struct Writer {
    out: String,
    dict: JsonKeyDict,
}

impl Writer {
    fn json(&mut self, value: &[u8]) -> Result<()> {
        self.out.push_str(&DjbRef::new(value)?.to_json_string(&self.dict));
        Ok(())
    }

    fn quoted(&mut self, text: &str) -> Result<()> {
        self.json(&build_string(text))
    }

    /// How strongly the parts of a node hold together. Parts that hold no stronger need parentheses.
    fn strength(node: &Node) -> u8 {
        match node {
            Node::Or(..) => 0,
            Node::And(..) => 1,
            Node::Compare(..) | Node::StartsWith(..) => 2,
            Node::Arithmetic(Op::Add | Op::Sub, ..) => 3,
            Node::Arithmetic(..) => 4,
            Node::Neg(_) | Node::Plus(_) => 5,
            _ => 6,
        }
    }

    fn part(&mut self, part: &Node, of: &Node) -> Result<()> {
        self.node(part, Self::strength(part) <= Self::strength(of))
    }

    fn pair(&mut self, of: &Node, left: &Node, sign: &str, right: &Node) -> Result<()> {
        self.part(left, of)?;
        self.out.push_str(&format!(" {sign} "));
        self.part(right, of)
    }

    fn enclosed(&mut self, before: &str, node: &Node, after: &str) -> Result<()> {
        self.out.push_str(before);
        self.node(node, false)?;
        self.out.push_str(after);
        Ok(())
    }

    fn node(&mut self, node: &Node, parentheses: bool) -> Result<()> {
        if stack::is_low() {
            return stack::grow(|| self.node(node, parentheses));
        }
        let operation = Self::strength(node) < 6 || matches!(node, Node::LikeRegex { .. });
        let parentheses = parentheses && operation;
        if parentheses {
            self.out.push('(');
        }
        match node {
            Node::Root => self.out.push('$'),
            Node::Current => self.out.push('@'),
            Node::Last => self.out.push_str("last"),
            Node::Variable(name) => {
                self.out.push('$');
                self.quoted(name)?;
            }
            Node::Literal(value) => self.json(value)?,
            Node::Step(inner, step) => {
                let number = matches!(&**inner, Node::Literal(v) if DjbRef::new(v)?.type_name() == "number");
                if number || matches!(**inner, Node::Not(_) | Node::Exists(_) | Node::IsUnknown(_)) {
                    self.enclosed("(", inner, ")")?;
                } else {
                    self.node(inner, true)?;
                }
                self.step(step)?;
            }
            Node::Neg(inner) | Node::Plus(inner) => {
                self.out.push(if matches!(node, Node::Neg(_)) { '-' } else { '+' });
                self.part(inner, node)?;
            }
            Node::Arithmetic(op, a, b) | Node::Compare(op, a, b) => self.pair(node, a, op.sign(), b)?,
            Node::And(a, b) => self.pair(node, a, "&&", b)?,
            Node::Or(a, b) => self.pair(node, a, "||", b)?,
            Node::StartsWith(a, b) => self.pair(node, a, "starts with", b)?,
            Node::LikeRegex { of, pattern, flags, .. } => {
                self.part(of, node)?;
                self.out.push_str(" like_regex ");
                self.quoted(pattern)?;
                if !flags.is_empty() {
                    self.out.push_str(&format!(" flag \"{flags}\""));
                }
            }
            Node::Not(inner) => self.enclosed("!(", inner, ")")?,
            Node::Exists(inner) => self.enclosed("exists (", inner, ")")?,
            Node::IsUnknown(inner) => self.enclosed("(", inner, ") is unknown")?,
        }
        if parentheses {
            self.out.push(')');
        }
        Ok(())
    }

    fn step(&mut self, step: &Step) -> Result<()> {
        match step {
            Step::Key(key) => {
                self.out.push('.');
                self.quoted(key)?;
            }
            Step::AnyKey => self.out.push_str(".*"),
            Step::AnyItem => self.out.push_str("[*]"),
            Step::Deep(first, last) => {
                let level = |n: u32| if n == u32::MAX { "last".to_owned() } else { n.to_string() };
                self.out.push_str(&match (*first, *last) {
                    (0, u32::MAX) => ".**".to_owned(),
                    (first, last) if first == last => format!(".**{{{}}}", level(first)),
                    (first, last) => format!(".**{{{} to {}}}", level(first), level(last)),
                });
            }
            Step::Items(ranges) => {
                for (i, (first, last)) in ranges.iter().enumerate() {
                    self.enclosed(if i == 0 { "[" } else { "," }, first, "")?;
                    if let Some(last) = last {
                        self.enclosed(" to ", last, "")?;
                    }
                }
                self.out.push(']');
            }
            Step::Filter(condition) => self.enclosed("?(", condition, ")")?,
            Step::Method(method) => {
                self.out.push_str(&format!(".{}(", method.name));
                if let Some(format) = &method.format {
                    self.quoted(format)?;
                }
                let numbers: Vec<String> = method.numbers.iter().map(Decimal::to_string).collect();
                self.out.push_str(&format!("{})", numbers.join(",")));
            }
        }
        Ok(())
    }
}

/// Checks a path and gives it as PostgreSQL shows it.
pub fn canonical(path: &str) -> Result<String> {
    let path = cached(path)?;
    let mut writer = Writer { out: if path.strict { "strict ".into() } else { String::new() }, dict: JsonKeyDict::new() };
    writer.node(&path.node, true)?;
    Ok(writer.out)
}

// ---------------------------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------------------------

/// A value that a path has found. A date or time is also there as the text that JSON has for it.
#[derive(Clone)]
struct Item<'a> {
    json: Cow<'a, [u8]>,
    moment: Option<Moment>,
}

impl<'a> Item<'a> {
    fn owned(json: Vec<u8>) -> Item<'a> {
        Item { json: Cow::Owned(json), moment: None }
    }

    fn borrowed(json: &'a [u8]) -> Item<'a> {
        Item { json: Cow::Borrowed(json), moment: None }
    }

    fn moment(moment: Moment) -> Item<'a> {
        Item { json: Cow::Owned(build_string(&moment.text())), moment: Some(moment) }
    }

    /// The text of a string, which a date is not.
    fn text(&self) -> Result<Option<&str>> {
        Ok(if self.moment.is_some() { None } else { DjbRef::new(&self.json)?.as_str() })
    }
}

fn error(code: &'static str, message: impl Into<String>) -> DovetailError {
    DovetailError::sql(code, message)
}

/// If `silent` and the operators `@?` and `@@` hide the error.
pub fn can_be_silenced(e: &DovetailError) -> bool {
    matches!(e, DovetailError::Sql { code, .. } if code.starts_with("22"))
}

/// What can be found without making lists.
pub enum Quick<'a> {
    Found(DjbRef<'a>),
    Nothing,
    /// It takes the whole evaluation.
    Unknown,
}

/// How many steps of a path [`quick`] follows.
const QUICK_STEPS: usize = 16;

/// Follows a path of plain keys and numbers like `$.a[0].b`.
fn quick<'a>(
    strict: bool, root: DjbRef<'a>, dict: &JsonKeyDict, node: &Node, current: Option<&Item<'a>>, steps: usize,
) -> Quick<'a> {
    let (inner, step) = match node {
        Node::Root => return Quick::Found(root),
        Node::Current => {
            return match current {
                Some(Item { json: Cow::Borrowed(json), moment: None }) => DjbRef::new(json).map_or(Quick::Unknown, Quick::Found),
                _ => Quick::Unknown,
            };
        }
        Node::Step(inner, step) if steps > 0 => (inner, step),
        _ => return Quick::Unknown,
    };
    let found = match step {
        Step::Key(_) | Step::Items(_) => quick(strict, root, dict, inner, current, steps - 1),
        _ => return Quick::Unknown,
    };
    let Quick::Found(value) = found else { return found };
    let part = match (step, value.tag()) {
        (Step::Key(key), DjbTag::Object) => value.object_get(key, dict),
        (Step::Key(_), tag) if tag != DjbTag::Array => None,
        (Step::Items(ranges), DjbTag::Array) => match &ranges[..] {
            [(Node::Literal(index), None)] => match DjbRef::new(index).ok().and_then(|i| i.as_i64()) {
                Some(index) if (0..i32::MAX as i64).contains(&index) => value.array_get(index as isize),
                _ => return Quick::Unknown,
            },
            _ => return Quick::Unknown,
        },
        _ => return Quick::Unknown,
    };
    match part {
        Some(part) => Quick::Found(part),
        // That is an error in strict mode.
        None if strict => Quick::Unknown,
        None => Quick::Nothing,
    }
}

/// If a comparison of two values that are no moments is true. `None` if they cannot be compared.
fn compared(op: Op, x: DjbRef<'_>, y: DjbRef<'_>) -> Option<bool> {
    if x.type_name() != y.type_name() {
        // Null is comparable with everything but equal only to itself.
        let null = x.tag() == DjbTag::Null || y.tag() == DjbTag::Null;
        return null.then_some(op == Op::Ne);
    }
    if matches!(x.tag(), DjbTag::Array | DjbTag::Object) {
        return None;
    }
    Some(op.holds(compare_json(x, y)))
}

struct Run<'a> {
    strict: bool,
    root: DjbRef<'a>,
    variables: Option<DjbRef<'a>>,
    dict: &'a JsonKeyDict,
    clock: SessionClock<'a>,
}

/// What `@` and `last` mean.
#[derive(Clone, Copy)]
struct Place<'c, 'a> {
    current: Option<&'c Item<'a>>,
    last: Option<i64>,
}

fn read<'x>(item: &'x Item<'_>) -> Result<DjbRef<'x>> {
    DjbRef::new(&item.json)
}

/// Parts of an item: borrowed from the document if the item is.
fn parts<'a>(item: &Item<'a>, f: impl Fn(DjbRef<'_>) -> Vec<(usize, usize)>) -> Result<Vec<Item<'a>>> {
    let ranges = f(read(item)?);
    Ok(ranges
        .into_iter()
        .map(|(from, to)| match &item.json {
            Cow::Borrowed(b) => Item::borrowed(&b[from..to]),
            Cow::Owned(b) => Item::owned(b[from..to].to_vec()),
        })
        .collect())
}

/// Where the value lies inside the bytes of the one that contains it.
fn range(outer: DjbRef<'_>, inner: DjbRef<'_>) -> (usize, usize) {
    let from = inner.as_bytes().as_ptr() as usize - outer.as_bytes().as_ptr() as usize;
    (from, from + inner.encoded_len())
}

fn items<'a>(item: &Item<'a>) -> Result<Vec<Item<'a>>> {
    if let Cow::Borrowed(all) = item.json {
        return Ok(DjbRef::new(all)?.array_iter().into_iter().flatten().map(|i| Item::borrowed(i.as_bytes())).collect());
    }
    parts(item, |d| d.array_iter().into_iter().flatten().map(|i| range(d, i)).collect())
}

fn number(item: &Item<'_>) -> Result<Option<Decimal>> {
    let json = read(item)?;
    Ok(match json.tag() {
        DjbTag::Int64 | DjbTag::Float64 => match json_number(json) {
            Value::Int64(n) => Some(Decimal::from_i64(n)),
            Value::Decimal(d) => Some(d),
            _ => return Err(error("22003", "value overflows numeric format")),
        },
        _ => None,
    })
}

fn from_number<'a>(d: Decimal) -> Result<Item<'a>> {
    Ok(Item::owned(build_number(&d.to_string())?))
}

impl<'a> Run<'a> {
    fn eval(&self, node: &Node, place: Place<'_, 'a>) -> Result<Vec<Item<'a>>> {
        if stack::is_low() {
            return stack::grow(|| self.eval(node, place));
        }
        Ok(match node {
            Node::Root => vec![Item::borrowed(&self.root.as_bytes()[..self.root.encoded_len()])],
            Node::Current => match place.current {
                Some(item) => vec![item.clone()],
                None => return Err(error("42601", "@ is not allowed in root expressions")),
            },
            Node::Last => match place.last {
                Some(n) => vec![from_number(Decimal::from_i64(n))?],
                None => return Err(error("42601", "LAST is allowed only in array subscripts")),
            },
            Node::Variable(name) => {
                let found = self.variables.and_then(|v| v.object_get(name, self.dict));
                let found = found.ok_or_else(|| error("42704", format!("could not find jsonpath variable \"{name}\"")))?;
                vec![Item::borrowed(&found.as_bytes()[..found.encoded_len()])]
            }
            Node::Literal(value) => vec![Item::owned(value.clone())],
            Node::Neg(inner) | Node::Plus(inner) => {
                let mut out = vec![];
                for item in self.unwrapped(inner, place)? {
                    let not_number = || error("2203B", "operand of unary jsonpath operator is not a numeric value");
                    let d = number(&item)?.ok_or_else(not_number)?;
                    out.push(from_number(if matches!(node, Node::Neg(_)) { d.neg() } else { d })?);
                }
                out
            }
            Node::Arithmetic(op, left, right) => {
                let sign = op.sign();
                let operand = |node: &Node, side: &str| {
                    let message = || {
                        error("22038", format!("{side} operand of jsonpath operator {sign} is not a single numeric value"))
                    };
                    match &self.unwrapped(node, place)?[..] {
                        [one] => number(one)?.ok_or_else(message),
                        _ => Err(message()),
                    }
                };
                let (x, y) = (operand(left, "left")?, operand(right, "right")?);
                vec![from_number(match op {
                    Op::Add => x.checked_add(&y)?,
                    Op::Sub => x.checked_sub(&y)?,
                    Op::Mul => x.checked_mul(&y)?,
                    Op::Div => x.checked_div(&y)?,
                    _ => x.checked_rem(&y)?,
                })?]
            }
            Node::Step(inner, step) => {
                match quick(self.strict, self.root, self.dict, node, place.current, QUICK_STEPS) {
                    Quick::Found(one) => return Ok(vec![Item::borrowed(one.as_bytes())]),
                    Quick::Nothing => return Ok(vec![]),
                    Quick::Unknown => {}
                }
                let mut out = vec![];
                for item in self.eval(inner, place)? {
                    self.step(item, step, place, &mut out)?;
                }
                out
            }
            condition => vec![Item::owned(self.test(condition, place)?.map_or_else(build_null, build_bool))],
        })
    }

    /// The results of a node, in lax mode with the items of arrays in place of the arrays.
    fn unwrapped(&self, node: &Node, place: Place<'_, 'a>) -> Result<Vec<Item<'a>>> {
        let found = self.eval(node, place)?;
        if self.strict {
            return Ok(found);
        }
        let mut out = vec![];
        for item in found {
            if read(&item)?.tag() == DjbTag::Array {
                out.extend(items(&item)?);
            } else {
                out.push(item);
            }
        }
        Ok(out)
    }

    fn step(&self, item: Item<'a>, step: &Step, place: Place<'_, 'a>, out: &mut Vec<Item<'a>>) -> Result<()> {
        let tag = read(&item)?.tag();
        let unwraps = match step {
            Step::Key(_) | Step::AnyKey | Step::Filter(_) => true,
            Step::Method(method) => method.name != "type" && method.name != "size",
            _ => false,
        };
        if unwraps && !self.strict && tag == DjbTag::Array {
            for item in items(&item)? {
                self.apply(item, step, place, out)?;
            }
            return Ok(());
        }
        self.apply(item, step, place, out)
    }

    fn apply(&self, item: Item<'a>, step: &Step, place: Place<'_, 'a>, out: &mut Vec<Item<'a>>) -> Result<()> {
        let tag = read(&item)?.tag();
        match step {
            Step::Key(key) => {
                if let (Cow::Borrowed(object), DjbTag::Object) = (&item.json, tag) {
                    if let Some(value) = DjbRef::new(object)?.object_get(key, self.dict) {
                        out.push(Item::borrowed(value.as_bytes()));
                        return Ok(());
                    }
                }
                let found = parts(&item, |d| d.object_get(key, self.dict).map(|v| range(d, v)).into_iter().collect())?;
                if found.is_empty() && self.strict {
                    return Err(error("2203A", match tag {
                        DjbTag::Object => format!("JSON object does not contain key \"{key}\""),
                        _ => "jsonpath member accessor can only be applied to an object".into(),
                    }));
                }
                out.extend(found);
            }
            Step::AnyKey => {
                if tag != DjbTag::Object && self.strict {
                    return Err(error("2203C", "jsonpath wildcard member accessor can only be applied to an object"));
                }
                out.extend(self.children(&item)?.into_iter().filter(|_| tag == DjbTag::Object));
            }
            Step::Deep(first, last) => self.descend(item, 0, *first, *last, out)?,
            Step::AnyItem => match tag {
                DjbTag::Array => out.extend(items(&item)?),
                _ if self.strict => {
                    return Err(error("22039", "jsonpath wildcard array accessor can only be applied to an array"));
                }
                _ => out.push(item),
            },
            Step::Items(ranges) => {
                if tag != DjbTag::Array && self.strict {
                    return Err(error("22039", "jsonpath array accessor can only be applied to an array"));
                }
                let all = if tag == DjbTag::Array { items(&item)? } else { vec![item] };
                let inside = Place { last: Some(all.len() as i64 - 1), ..place };
                let index = |node: &Node| match &self.eval(node, inside)?[..] {
                    [one] => match number(one)?.and_then(|d| d.trunc(0).ok()?.to_i64()) {
                        Some(n) => Ok(n),
                        None => Err(error("22033", "jsonpath array subscript is not a single numeric value")),
                    },
                    _ => Err(error("22033", "jsonpath array subscript is not a single numeric value")),
                };
                for (first, last) in ranges {
                    let first = index(first)?;
                    let last = last.as_ref().map_or(Ok(first), index)?;
                    if self.strict && (first < 0 || first > last || last >= all.len() as i64) {
                        return Err(error("22033", "jsonpath array subscript is out of bounds"));
                    }
                    for i in first.max(0)..=last.min(all.len() as i64 - 1) {
                        out.push(all[i as usize].clone());
                    }
                }
            }
            Step::Filter(condition) => {
                if self.test(condition, Place { current: Some(&item), ..place })? == Some(true) {
                    out.push(item);
                }
            }
            Step::Method(method) => self.method(item, method, out)?,
        }
        Ok(())
    }

    fn children(&self, item: &Item<'a>) -> Result<Vec<Item<'a>>> {
        parts(item, |d| match d.tag() {
            DjbTag::Array => d.array_iter().into_iter().flatten().map(|v| range(d, v)).collect(),
            _ => d.sorted_entries(self.dict).into_iter().map(|(_, v)| range(d, v)).collect(),
        })
    }

    fn descend(&self, item: Item<'a>, level: u32, first: u32, last: u32, out: &mut Vec<Item<'a>>) -> Result<()> {
        let children = match read(&item)?.tag() {
            DjbTag::Array | DjbTag::Object if level < last => self.children(&item)?,
            _ => vec![],
        };
        // `last` on both sides means the values that contain no others.
        let wanted = if first == u32::MAX { children.is_empty() } else { level >= first };
        if wanted {
            out.push(item);
        }
        for child in children {
            self.descend(child, level + 1, first, last, out)?;
        }
        Ok(())
    }

    fn method(&self, item: Item<'a>, method: &Method, out: &mut Vec<Item<'a>>) -> Result<()> {
        let name = method.name.as_str();
        let target = match name {
            "datetime" => Some(None),
            "date" => Some(Some(Kind::Date)),
            "time" => Some(Some(Kind::Time)),
            "time_tz" => Some(Some(Kind::TimeTz)),
            "timestamp" => Some(Some(Kind::Timestamp)),
            "timestamp_tz" => Some(Some(Kind::TimestampTz)),
            _ => None,
        };
        if let Some(target) = target {
            out.push(Item::moment(self.to_moment(&item, method, target)?));
            return Ok(());
        }
        let json = read(&item)?;
        let not_number = || error("22036", format!("jsonpath item method .{name}() can only be applied to a numeric value"));
        let invalid = |text: &str| error("22036", format!("argument \"{text}\" of jsonpath item method .{name}() is invalid"));
        let own_text = || json.to_pg_text(self.dict).unwrap_or_else(|| "null".into());
        let text = item.text()?;
        // Numbers, and texts that are read as another type.
        let to_number = |ty: SqlType| match number(&item)? {
            _ if text.is_some() => {
                let text = text.unwrap_or_default();
                let d = match parse_plain(text, &ty).map_err(|_| invalid(text))? {
                    Value::Int64(n) => Decimal::from_i64(n),
                    Value::Float64(n) => Decimal::from_f64(n)?,
                    Value::Decimal(d) => d,
                    _ => return Err(invalid(text)),
                };
                if d.is_finite() { Ok(d) } else { Err(invalid(text)) }
            }
            Some(d) => Ok(d),
            None => Err(error("22036", format!("jsonpath item method .{name}() can only be applied to a string or numeric value"))),
        };
        let result = match name {
            "type" => build_string(item.moment.map_or(json.type_name(), |m| m.kind.name())),
            "size" => match json.array_len() {
                Some(n) => build_number(&n.to_string())?,
                None if self.strict => {
                    return Err(error("22039", "jsonpath item method .size() can only be applied to an array"));
                }
                None => build_number("1")?,
            },
            "double" => {
                let d = to_number(SqlType::Float8)?;
                if d.to_f64().is_infinite() {
                    return Err(invalid(&own_text()));
                }
                build_number(&d.to_string())?
            }
            "number" => build_number(&to_number(SqlType::Numeric(None))?.to_string())?,
            "decimal" => {
                let d = to_number(SqlType::Numeric(None))?;
                let argument = |n: &Decimal| n.to_i64().and_then(|n| i32::try_from(n).ok());
                let mut arguments = vec![];
                for n in &method.numbers {
                    arguments.push(argument(n).ok_or_else(|| invalid(&n.to_string()))?);
                }
                let Some(&precision) = arguments.first() else {
                    out.push(from_number(d)?);
                    return Ok(());
                };
                let scale = arguments.get(1).copied().unwrap_or(0);
                if !(1..=1000).contains(&precision) {
                    let message = format!("NUMERIC precision {precision} must be between 1 and 1000");
                    return Err(error("22023", message));
                }
                if !(-1000..=1000).contains(&scale) {
                    return Err(error("22023", format!("NUMERIC scale {scale} must be between -1000 and 1000")));
                }
                let ty = SqlType::Numeric(Some((precision as u16, scale as i16)));
                match apply_modifier(Value::Decimal(d), &ty, true).map_err(|_| invalid(&own_text()))? {
                    Value::Decimal(d) => build_number(&d.to_string())?,
                    _ => return Err(invalid(&own_text())),
                }
            }
            "integer" | "bigint" => {
                let ty = if name == "integer" { SqlType::Int4 } else { SqlType::Int8 };
                let n = to_number(ty)?.to_i64();
                let n = n.filter(|n| name == "bigint" || i32::try_from(*n).is_ok()).ok_or_else(|| invalid(&own_text()))?;
                build_number(&n.to_string())?
            }
            "ceiling" => build_number(&number(&item)?.ok_or_else(not_number)?.to_integer(true)?.to_string())?,
            "floor" => build_number(&number(&item)?.ok_or_else(not_number)?.to_integer(false)?.to_string())?,
            "abs" => build_number(&number(&item)?.ok_or_else(not_number)?.abs().to_string())?,
            "boolean" => {
                let found = match (json.tag(), text, number(&item)?) {
                    (DjbTag::True, ..) => true,
                    (DjbTag::False, ..) => false,
                    (_, Some(text), _) => crate::cast::parse_bool(text).ok_or_else(|| invalid(text))?,
                    (.., Some(d)) => {
                        let whole = d.normalize().scale() <= 0;
                        let n = d.to_i64().filter(|n| whole && i32::try_from(*n).is_ok());
                        n.ok_or_else(|| invalid(&d.to_string()))? != 0
                    }
                    _ => {
                        let message = "jsonpath item method .boolean() can only be applied to a boolean, string, or numeric value";
                        return Err(error("22036", message));
                    }
                };
                build_bool(found)
            }
            "string" => match json.tag() {
                DjbTag::Array | DjbTag::Object | DjbTag::Null => {
                    let message = "jsonpath item method .string() can only be applied to a boolean, string, numeric, or datetime value";
                    return Err(error("22036", message));
                }
                _ => build_string(&own_text()),
            },
            _ => {
                if json.tag() != DjbTag::Object {
                    return Err(error("2203C", "jsonpath item method .keyvalue() can only be applied to an object"));
                }
                let keys = ["id", "key", "value"].map(|k| self.dict.intern(k));
                for (key, value) in json.sorted_entries(self.dict) {
                    let (id, key) = (build_number("0")?, build_string(&key));
                    let value = &value.as_bytes()[..value.encoded_len()];
                    out.push(Item::owned(build_object([(keys[0], &id[..]), (keys[1], &key[..]), (keys[2], value)])));
                }
                return Ok(());
            }
        };
        out.push(Item::owned(result));
        Ok(())
    }

    fn to_moment(&self, item: &Item<'a>, method: &Method, target: Option<Kind>) -> Result<Moment> {
        let name = &method.name;
        let not_text = || error("22031", format!("jsonpath item method .{name}() can only be applied to a string"));
        let text = item.text()?.ok_or_else(not_text)?;
        if let Some(format) = &method.format {
            return Moment::parse_with(text, format, self.clock.zone);
        }
        let unknown = || error("22031", format!("{name} format is not recognized: \"{text}\""));
        let found = Moment::parse(text, self.clock.zone).ok_or_else(unknown)?;
        let Some(target) = target else { return Ok(found) };
        let found = found.convert(target, self.clock)?.ok_or_else(unknown)?;
        let digits = method.numbers.first().map(|n| n.to_i64().filter(|n| *n <= i32::MAX as i64));
        Ok(match digits {
            None => found,
            Some(Some(n)) => found.round(n.min(6) as u8),
            Some(None) => {
                let message = format!("time precision of jsonpath item method .{name}() is out of range for type integer");
                return Err(error("22031", message));
            }
        })
    }

    /// The truth of a condition, `None` if it is unknown. Errors inside make it unknown.
    fn test(&self, node: &Node, place: Place<'_, 'a>) -> Result<Option<bool>> {
        if stack::is_low() {
            return stack::grow(|| self.test(node, place));
        }
        let hidden = |result: Result<Vec<Item<'a>>>| match result {
            Ok(found) => Ok(Some(found)),
            Err(e) if can_be_silenced(&e) => Ok(None),
            Err(e) => Err(e),
        };
        Ok(match node {
            Node::And(a, b) => match self.test(a, place)? {
                Some(false) => Some(false),
                a => match (a, self.test(b, place)?) {
                    (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                },
            },
            Node::Or(a, b) => match self.test(a, place)? {
                Some(true) => Some(true),
                a => match (a, self.test(b, place)?) {
                    (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                },
            },
            Node::Not(a) => self.test(a, place)?.map(|x| !x),
            Node::IsUnknown(a) => Some(self.test(a, place)?.is_none()),
            Node::Exists(a) => hidden(self.eval(a, place))?.map(|found| !found.is_empty()),
            Node::Compare(op, a, b) => {
                if let (Some(x), Some(y)) = (self.quick_operand(a, place), self.quick_operand(b, place)) {
                    return Ok(compared(*op, x, y));
                }
                let (left, right) = (hidden(self.unwrapped(a, place))?, hidden(self.unwrapped(b, place))?);
                let (Some(left), Some(right)) = (left, right) else { return Ok(None) };
                self.any(left.iter().flat_map(|x| right.iter().map(move |y| self.compare(*op, x, y))))?
            }
            Node::LikeRegex { of: a, pattern, own, .. } => {
                let Some(found) = hidden(self.unwrapped(a, place))? else { return Ok(None) };
                let regex = regex::cached(pattern, own)?;
                self.any(found.iter().map(|item| match item.text()? {
                    Some(s) => regex.is_match(&s.chars().collect::<Vec<_>>()).map(Some),
                    None => Ok(None),
                }))?
            }
            Node::StartsWith(a, start) => {
                let Some(found) = hidden(self.unwrapped(a, place))? else { return Ok(None) };
                let start = self.eval(start, place)?;
                let Some(start) = start.first().map(read).transpose()?.and_then(|s| s.as_str()) else { return Ok(None) };
                self.any(found.iter().map(|item| Ok(item.text()?.map(|s| s.starts_with(start)))))?
            }
            _ => return Err(error("XX000", "jsonpath expression is not a condition")),
        })
    }

    fn compare(&self, op: Op, a: &Item<'_>, b: &Item<'_>) -> Result<Option<bool>> {
        let (x, y) = (read(a)?, read(b)?);
        Ok(match (a.moment, b.moment) {
            (Some(a), Some(b)) => a.compare(b, self.clock)?.map(|order| op.holds(order)),
            (None, None) => compared(op, x, y),
            // Another kind than that of a moment, which is a string here.
            _ if x.tag() != DjbTag::String || y.tag() != DjbTag::String => compared(op, x, y),
            _ => None,
        })
    }

    /// The operand of a comparison if it is one value that is quick to find.
    fn quick_operand<'x>(&'x self, node: &'x Node, place: Place<'x, 'a>) -> Option<DjbRef<'x>> {
        let found = match node {
            Node::Literal(value) => DjbRef::new(value).ok()?,
            _ => match quick(self.strict, self.root, self.dict, node, place.current, QUICK_STEPS) {
                Quick::Found(one) => one,
                _ => return None,
            },
        };
        // In lax mode the items of an array are compared.
        (found.tag() != DjbTag::Array).then_some(found)
    }

    /// If one of the tests is true. In strict mode one that is unknown makes all unknown.
    fn any(&self, tests: impl Iterator<Item = Result<Option<bool>>>) -> Result<Option<bool>> {
        let (mut found, mut unknown) = (false, false);
        for test in tests {
            match test? {
                Some(true) if !self.strict => return Ok(Some(true)),
                Some(true) => found = true,
                None if self.strict => return Ok(None),
                None => unknown = true,
                Some(false) => {}
            }
        }
        Ok(if found { Some(true) } else if unknown { None } else { Some(false) })
    }
}

impl Path {
    pub fn parse(path: &str) -> Result<Path> {
        if path.trim().is_empty() {
            return Err(error("22P02", format!("invalid input syntax for type jsonpath: \"{path}\"")));
        }
        let tokens = lex(path)?;
        let mut parser = Parser { path, tokens, at: 0, depth: 0, links: 0, filters: 0, in_subscript: false };
        let strict = parser.eat_word("strict");
        if !strict {
            parser.eat_word("lax");
        }
        let node = parser.parse_or()?;
        if *parser.peek() != Token::End {
            return Err(parser.error());
        }
        Ok(Path { strict, node })
    }

    /// What the path finds if that is easy to tell.
    pub fn quick<'a>(&self, root: DjbRef<'a>, dict: &JsonKeyDict) -> Quick<'a> {
        quick(self.strict, root, dict, &self.node, None, QUICK_STEPS)
    }

    pub fn query<'a>(
        &self,
        root: DjbRef<'a>,
        variables: Option<DjbRef<'a>>,
        dict: &'a JsonKeyDict,
        clock: SessionClock<'a>,
    ) -> Result<Vec<Cow<'a, [u8]>>> {
        let run = Run { strict: self.strict, root, variables, dict, clock };
        let found = run.eval(&self.node, Place { current: None, last: None })?;
        Ok(found.into_iter().map(|item| item.json).collect())
    }
}

pub fn cached(path: &str) -> Result<Rc<Path>> {
    thread_local! {
        static CACHE: RefCell<HashMap<String, Rc<Path>, FastState>> = RefCell::default();
    }
    CACHE.with_borrow_mut(|cache| {
        if let Some(found) = cache.get(path) {
            return Ok(found.clone());
        }
        let parsed = Rc::new(Path::parse(path)?);
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(path.to_owned(), parsed.clone());
        Ok(parsed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answers are PostgreSQL's.
    #[test]
    fn finds_like_postgresql() {
        let dict = JsonKeyDict::new();
        let variables = parse_json_to_djb(r#"{"x":1}"#, &dict).unwrap();
        let clock = SessionClock { zone: dovetail_common::timezone::Zone::utc(), now: 0, use_zone: false };
        for (doc, path, expected) in [
            ("[1,2,3,4]", "$[1 to last]", Ok("[2, 3, 4]")),
            (r#"{"a":[{"b":1},{"b":2}]}"#, "$.a.b", Ok("[1, 2]")),
            (r#"{"a":[{"b":1},{"b":2}]}"#, "$.a[*] ? (@.b > $x)", Ok(r#"[{"b": 2}]"#)),
            (r#"{"a":1.5}"#, "$.a.floor()", Ok("[1]")),
            (r#"[1,"2",null,{"a":2}]"#, "$[*].type()", Ok(r#"["number", "string", "null", "object"]"#)),
            (r#"{"a":1,"b":{"c":2}}"#, "$.**", Ok(r#"[{"a": 1, "b": {"c": 2}}, 1, {"c": 2}, 2]"#)),
            (
                r#"{"a":1,"b":2}"#,
                "$.keyvalue()",
                Ok(r#"[{"id": 0, "key": "a", "value": 1}, {"id": 0, "key": "b", "value": 2}]"#),
            ),
            ("[1,2]", "$.size()", Ok("[2]")),
            ("5", "-$ + 2 * 3", Ok("[1]")),
            (r#"["abc","xbc"]"#, r#"$[*] ? (@ like_regex "^A" flag "i")"#, Ok(r#"["abc"]"#)),
            (r#"["abc","xbc"]"#, r#"$[*] ? (@ starts with "x")"#, Ok(r#"["xbc"]"#)),
            (r#"{"a":[1,2]}"#, "$.a[last]", Ok("[2]")),
            (r#"{"a":1}"#, "strict $.b", Err("2203A")),
            ("[1]", "strict $.b", Err("2203A")),
            ("[1]", "$[5]", Ok("[]")),
            ("[1]", "strict $[5]", Err("22033")),
            (r#"{"a":1}"#, "$.a == 1", Ok("[true]")),
            ("1", "$.a[", Err("42601")),
            ("1", "$y", Err("42704")),
            (r#""a""#, "$ + 1", Err("22038")),
            (r#"{"a":[{"b":[5,6]}]}"#, "$.a[0].b[1]", Ok("[6]")),
            (r#"{"a":[{"b":[5,6]}]}"#, "$.a[1].b", Ok("[]")),
            (r#"{"a":[{"b":[5,6]}]}"#, "$.a[-1]", Ok("[]")),
            (r#"{"a":[{"b":[5,6]}]}"#, "$.a.b[0]", Ok("[5]")),
            (r#"{"a":[{"b":[5,6]}]}"#, "$.a[0].b", Ok("[[5, 6]]")),
            (r#"{"a":[{"b":[5,6]}]}"#, "strict $.a[0].b", Ok("[[5, 6]]")),
            (r#"{"a":[{"b":[5,6]}]}"#, "strict $.a[1]", Err("22033")),
            (r#"{"a":[{"b":[5,6]}]}"#, "strict $.a[0].c", Err("2203A")),
            (r#"{"a":7}"#, "$.a[0]", Ok("[7]")),
            (r#"{"a":7}"#, "$.a.b", Ok("[]")),
            (r#"{"a":7}"#, "strict $.a[0]", Err("22039")),
            (r#"[{"a":1,"b":1.0},{"a":2,"b":"2"},{"a":[3,4],"b":4},{"b":5}]"#, "$[*] ? (@.a == @.b).a", Ok("[1, [3, 4]]")),
            (r#"[{"a":1},{"a":null},{"a":"x"},{}]"#, "$[*] ? (@.a != null)", Ok(r#"[{"a": 1}, {"a": "x"}]"#)),
            (r#"[{"a":1},{"a":"x"},{}]"#, "$[*] ? ((@.a > 0) is unknown)", Ok(r#"[{"a": "x"}]"#)),
            (r#"["2020-01-01","x"]"#, r#"$[0].date() ? (@ == "2020-01-01")"#, Ok("[]")),
            ("1", "$ / 0", Err("22012")),
        ] {
            let json = parse_json_to_djb(doc, &dict).unwrap();
            let run = |p: Path| p.query(DjbRef::new(&json)?, Some(DjbRef::new(&variables)?), &dict, clock);
            let found = Path::parse(path).and_then(run).map(|found| {
                let array = dovetail_json::build_array(found.iter().map(|v| &**v));
                DjbRef::new(&array).unwrap().to_json_string(&dict)
            });
            let found = found.map_err(|e| if let DovetailError::Sql { code, .. } = e { code } else { "" });
            assert_eq!(found, expected.map(str::to_owned), "{path}");
        }
    }
}
