//! The path language of SQL/JSON: `$.a[*] ? (@.b > 1)`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use dovetail_common::{Decimal, DovetailError, Result, Value};
use dovetail_json::{
    build_bool, build_null, build_number, build_object, build_string, parse_json_to_djb, DjbRef, DjbTag, JsonKeyDict,
};

use crate::regex;
use crate::value::{compare, json_number};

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
    LikeRegex(Box<Node>, String, String),
    StartsWith(Box<Node>, Box<Node>),
    Exists(Box<Node>),
    IsUnknown(Box<Node>),
}

impl Node {
    fn is_condition(&self) -> bool {
        use Node::*;
        matches!(
            self,
            And(..) | Or(..) | Not(_) | Compare(..) | LikeRegex(..) | StartsWith(..) | Exists(_) | IsUnknown(_)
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
    Method(String),
}

pub struct Path {
    strict: bool,
    node: Node,
}

/// How deep a path may be nested.
const MAX_DEPTH: usize = 200;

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
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$' || !c.is_ascii();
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
    while let Some(c) = rest.chars().next() {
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
            let end = rest[1..].find(|c| !is_word(c)).map_or(rest.len(), |i| i + 1);
            tokens.push(Token::Variable(rest[1..end].into()));
            end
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
        } else if c != '$' && is_word(c) {
            let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
            tokens.push(Token::Word(rest[..end].into()));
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

struct Parser<'a> {
    path: &'a str,
    tokens: Vec<Token>,
    at: usize,
    depth: usize,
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
        let found = matches!(self.peek(), Token::Word(w) if w == word);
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

    fn condition(&self, node: Node) -> Result<Box<Node>> {
        if node.is_condition() { Ok(Box::new(node)) } else { Err(self.error()) }
    }

    fn value(&self, node: Node) -> Result<Box<Node>> {
        if node.is_condition() { Err(self.error()) } else { Ok(Box::new(node)) }
    }

    fn parse_or(&mut self) -> Result<Node> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(DovetailError::sql("54001", "jsonpath is nested too deeply"));
        }
        let mut left = self.parse_and()?;
        while self.eat("||") {
            let right = self.parse_and()?;
            left = Node::Or(self.condition(left)?, self.condition(right)?);
        }
        self.depth -= 1;
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Node> {
        let mut left = self.parse_comparison()?;
        while self.eat("&&") {
            let right = self.parse_comparison()?;
            left = Node::And(self.condition(left)?, self.condition(right)?);
        }
        Ok(left)
    }

    fn parse_comparison(&mut self) -> Result<Node> {
        if self.eat("!") {
            let inner = self.parse_comparison()?;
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
            Token::Word(w) if w == "like_regex" => {
                self.at += 1;
                let Token::Text(pattern) = self.next() else { return Err(self.error()) };
                let mut flags = String::new();
                if self.eat_word("flag") {
                    let Token::Text(given) = self.next() else { return Err(self.error()) };
                    flags = given;
                }
                if let Some(c) = flags.chars().find(|c| !"ismq".contains(*c)) {
                    let message = format!("unrecognized flag character \"{c}\" in LIKE_REGEX predicate");
                    return Err(DovetailError::sql("42601", message));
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
                return Ok(Node::LikeRegex(self.value(left)?, pattern, own));
            }
            Token::Word(w) if w == "starts" => {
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
            node = if sign == "-" { Node::Neg(inner) } else { Node::Plus(inner) };
        }
        Ok(node)
    }

    fn parse_primary(&mut self) -> Result<Node> {
        let at = self.at;
        Ok(match self.next() {
            Token::Symbol("$") => Node::Root,
            Token::Symbol("@") => Node::Current,
            Token::Variable(name) => Node::Variable(name),
            Token::Text(s) => Node::Literal(build_string(&s)),
            Token::Number(n) => {
                let number = build_number(&n.replace('_', "")).ok().or_else(|| {
                    // JSON does not know `.5` and `5.`, but paths do.
                    let d = Decimal::parse_str(&n).ok()?;
                    build_number(&d.to_string()).ok()
                });
                Node::Literal(number.ok_or_else(|| syntax_error(self.path, &n))?)
            }
            Token::Word(w) if w == "null" => Node::Literal(build_null()),
            Token::Word(w) if w == "true" || w == "false" => Node::Literal(build_bool(w == "true")),
            Token::Word(w) if w == "last" => Node::Last,
            Token::Word(w) if w == "exists" => {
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
                        Token::Word(name) if self.eat("(") => {
                            self.expect(")")?;
                            if !METHODS.contains(&name.as_str()) {
                                return Err(syntax_error(self.path, &name));
                            }
                            Step::Method(name)
                        }
                        Token::Word(key) => Step::Key(key),
                        // A key such as `$a` is not a variable here.
                        Token::Variable(key) => Step::Key(format!("${key}")),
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
                    loop {
                        let first = self.parse_sum()?;
                        let last = if self.eat_word("to") { Some(self.parse_sum()?) } else { None };
                        items.push((first, last));
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.expect("]")?;
                    Step::Items(items)
                }
            } else if self.eat("?") {
                self.expect("(")?;
                let inner = self.parse_or()?;
                let condition = self.condition(inner)?;
                self.expect(")")?;
                Step::Filter(condition)
            } else {
                return Ok(node);
            };
            node = Node::Step(self.value(node)?, step);
        }
    }

    fn parse_level(&mut self) -> Result<u32> {
        match self.next() {
            Token::Number(n) => n.parse().map_err(|_| self.error()),
            Token::Word(w) if w == "last" => Ok(u32::MAX),
            _ => Err(self.error()),
        }
    }
}

const METHODS: [&str; 13] = [
    "type", "size", "double", "ceiling", "floor", "abs", "keyvalue", "number", "integer", "bigint", "decimal", "boolean",
    "string",
];

// ---------------------------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------------------------

type Item<'a> = Cow<'a, [u8]>;

fn error(code: &'static str, message: impl Into<String>) -> DovetailError {
    DovetailError::sql(code, message)
}

/// If `silent` and the operators `@?` and `@@` hide the error.
pub fn can_be_silenced(e: &DovetailError) -> bool {
    matches!(e, DovetailError::Sql { code, .. } if code.starts_with("22"))
}

struct Run<'a> {
    strict: bool,
    root: DjbRef<'a>,
    variables: Option<DjbRef<'a>>,
    dict: &'a JsonKeyDict,
}

/// What `@` and `last` mean.
#[derive(Clone, Copy)]
struct Place<'c> {
    current: Option<&'c [u8]>,
    last: Option<i64>,
}

fn read<'x>(item: &'x Item<'_>) -> Result<DjbRef<'x>> {
    DjbRef::new(item)
}

/// Parts of an item: borrowed from the document if the item is.
fn parts<'a>(item: &Item<'a>, f: impl Fn(DjbRef<'_>) -> Vec<(usize, usize)>) -> Result<Vec<Item<'a>>> {
    let ranges = f(DjbRef::new(item)?);
    Ok(ranges
        .into_iter()
        .map(|(from, to)| match item {
            Cow::Borrowed(b) => Cow::Borrowed(&b[from..to]),
            Cow::Owned(b) => Cow::Owned(b[from..to].to_vec()),
        })
        .collect())
}

/// Where the value lies inside the bytes of the one that contains it.
fn range(outer: DjbRef<'_>, inner: DjbRef<'_>) -> (usize, usize) {
    let from = inner.as_bytes().as_ptr() as usize - outer.as_bytes().as_ptr() as usize;
    (from, from + inner.encoded_len())
}

fn items<'a>(item: &Item<'a>) -> Result<Vec<Item<'a>>> {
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
    Ok(Cow::Owned(build_number(&d.to_string())?))
}

impl<'a> Run<'a> {
    fn eval(&self, node: &Node, place: Place<'_>) -> Result<Vec<Item<'a>>> {
        Ok(match node {
            Node::Root => vec![Cow::Borrowed(&self.root.as_bytes()[..self.root.encoded_len()])],
            Node::Current => match place.current {
                Some(item) => vec![Cow::Owned(item.to_vec())],
                None => return Err(error("42601", "@ is not allowed in root expressions")),
            },
            Node::Last => match place.last {
                Some(n) => vec![from_number(Decimal::from_i64(n))?],
                None => return Err(error("42601", "LAST is allowed only in array subscripts")),
            },
            Node::Variable(name) => {
                let found = self.variables.and_then(|v| v.object_get(name, self.dict));
                let found = found.ok_or_else(|| error("42704", format!("could not find jsonpath variable \"{name}\"")))?;
                vec![Cow::Borrowed(&found.as_bytes()[..found.encoded_len()])]
            }
            Node::Literal(value) => vec![Cow::Owned(value.clone())],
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
                let sign = match op {
                    Op::Add => "+",
                    Op::Sub => "-",
                    Op::Mul => "*",
                    Op::Div => "/",
                    _ => "%",
                };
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
                let mut out = vec![];
                for item in self.eval(inner, place)? {
                    self.step(item, step, place, &mut out)?;
                }
                out
            }
            condition => vec![Cow::Owned(self.test(condition, place)?.map_or_else(build_null, build_bool))],
        })
    }

    /// The results of a node, in lax mode with the items of arrays in place of the arrays.
    fn unwrapped(&self, node: &Node, place: Place<'_>) -> Result<Vec<Item<'a>>> {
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

    fn step(&self, item: Item<'a>, step: &Step, place: Place<'_>, out: &mut Vec<Item<'a>>) -> Result<()> {
        let tag = read(&item)?.tag();
        let unwraps = match step {
            Step::Key(_) | Step::AnyKey | Step::Filter(_) => true,
            Step::Method(name) => name != "type" && name != "size",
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

    fn apply(&self, item: Item<'a>, step: &Step, place: Place<'_>, out: &mut Vec<Item<'a>>) -> Result<()> {
        let tag = read(&item)?.tag();
        match step {
            Step::Key(key) => {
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
            Step::Method(name) => self.method(item, name, out)?,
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

    fn method(&self, item: Item<'a>, name: &str, out: &mut Vec<Item<'a>>) -> Result<()> {
        let json = read(&item)?;
        let not_number = || error("22036", format!("jsonpath item method .{name}() can only be applied to a numeric value"));
        let invalid = |text: &str| error("22036", format!("argument \"{text}\" of jsonpath item method .{name}() is invalid"));
        let own_text = || json.to_pg_text(self.dict).unwrap_or_else(|| "null".into());
        // Numbers and the texts of numbers.
        let to_number = || match number(&item)? {
            Some(d) => Ok(d),
            None if json.tag() == DjbTag::String => {
                let text = json.as_str().unwrap_or_default();
                Decimal::parse_str(text).map_err(|_| invalid(text))
            }
            None => Err(error("22036", format!("jsonpath item method .{name}() can only be applied to a string or numeric value"))),
        };
        let result = match name {
            "type" => build_string(json.type_name()),
            "size" => match json.array_len() {
                Some(n) => build_number(&n.to_string())?,
                None if self.strict => {
                    return Err(error("22039", "jsonpath item method .size() can only be applied to an array"));
                }
                None => build_number("1")?,
            },
            "double" | "number" | "decimal" => build_number(&to_number()?.to_string())?,
            "integer" | "bigint" => {
                let n = to_number()?.to_i64();
                let n = n.filter(|n| name == "bigint" || i32::try_from(*n).is_ok()).ok_or_else(|| invalid(&own_text()))?;
                build_number(&n.to_string())?
            }
            "ceiling" => build_number(&number(&item)?.ok_or_else(not_number)?.to_integer(true)?.to_string())?,
            "floor" => build_number(&number(&item)?.ok_or_else(not_number)?.to_integer(false)?.to_string())?,
            "abs" => build_number(&number(&item)?.ok_or_else(not_number)?.abs().to_string())?,
            "boolean" => {
                let text = own_text();
                build_bool(crate::cast::parse_bool(&text).ok_or_else(|| invalid(&text))?)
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
                    out.push(Cow::Owned(build_object([(keys[0], &id[..]), (keys[1], &key[..]), (keys[2], value)])));
                }
                return Ok(());
            }
        };
        out.push(Cow::Owned(result));
        Ok(())
    }

    /// The truth of a condition, `None` if it is unknown. Errors inside make it unknown.
    fn test(&self, node: &Node, place: Place<'_>) -> Result<Option<bool>> {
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
                let (left, right) = (hidden(self.unwrapped(a, place))?, hidden(self.unwrapped(b, place))?);
                let (Some(left), Some(right)) = (left, right) else { return Ok(None) };
                self.any(left.iter().flat_map(|x| right.iter().map(move |y| compare_items(*op, x, y))))?
            }
            Node::LikeRegex(a, pattern, flags) => {
                let Some(found) = hidden(self.unwrapped(a, place))? else { return Ok(None) };
                let regex = regex::cached(pattern, flags)?;
                self.any(found.iter().map(|item| match read(item)?.as_str() {
                    Some(s) => regex.is_match(&s.chars().collect::<Vec<_>>()).map(Some),
                    None => Ok(None),
                }))?
            }
            Node::StartsWith(a, start) => {
                let Some(found) = hidden(self.unwrapped(a, place))? else { return Ok(None) };
                let start = self.eval(start, place)?;
                let Some(start) = start.first().map(read).transpose()?.and_then(|s| s.as_str()) else { return Ok(None) };
                self.any(found.iter().map(|item| Ok(read(item)?.as_str().map(|s| s.starts_with(start)))))?
            }
            _ => return Err(error("XX000", "jsonpath expression is not a condition")),
        })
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

fn compare_items(op: Op, a: &Item<'_>, b: &Item<'_>) -> Result<Option<bool>> {
    let (x, y) = (read(a)?, read(b)?);
    let kind = |d: DjbRef<'_>| d.type_name();
    if kind(x) != kind(y) {
        // Null is comparable with everything but equal only to itself.
        let null = x.tag() == DjbTag::Null || y.tag() == DjbTag::Null;
        return Ok(if null { Some(op == Op::Ne) } else { None });
    }
    if matches!(x.tag(), DjbTag::Array | DjbTag::Object) {
        return Ok(None);
    }
    let order = compare(&Value::Jsonb(a.to_vec()), &Value::Jsonb(b.to_vec()));
    Ok(Some(match op {
        Op::Eq => order.is_eq(),
        Op::Ne => order.is_ne(),
        Op::Lt => order.is_lt(),
        Op::Le => order.is_le(),
        Op::Gt => order.is_gt(),
        _ => order.is_ge(),
    }))
}

impl Path {
    pub fn parse(path: &str) -> Result<Path> {
        let mut parser = Parser { path, tokens: lex(path)?, at: 0, depth: 0 };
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

    pub fn query(&self, root: DjbRef<'_>, variables: Option<DjbRef<'_>>, dict: &JsonKeyDict) -> Result<Vec<Vec<u8>>> {
        if variables.is_some_and(|v| v.tag() != DjbTag::Object) {
            return Err(error("22023", "\"vars\" argument is not an object"));
        }
        let run = Run { strict: self.strict, root, variables, dict };
        let found = run.eval(&self.node, Place { current: None, last: None })?;
        Ok(found.into_iter().map(Cow::into_owned).collect())
    }
}

pub fn cached(path: &str) -> Result<Rc<Path>> {
    thread_local! {
        static CACHE: RefCell<HashMap<String, Rc<Path>>> = RefCell::default();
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
            ("1", "$ / 0", Err("22012")),
        ] {
            let json = parse_json_to_djb(doc, &dict).unwrap();
            let run = |p: Path| p.query(DjbRef::new(&json)?, Some(DjbRef::new(&variables)?), &dict);
            let found = Path::parse(path).and_then(run).map(|found| {
                let array = dovetail_json::build_array(found.iter().map(Vec::as_slice));
                DjbRef::new(&array).unwrap().to_json_string(&dict)
            });
            let found = found.map_err(|e| if let DovetailError::Sql { code, .. } = e { code } else { "" });
            assert_eq!(found, expected.map(str::to_owned), "{path}");
        }
    }
}
