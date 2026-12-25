//! PostgreSQL's full-text search: `tsvector`, `tsquery`, how well they match, and the
//! configurations `english`, `turkish` and `simple`. Values are kept as the text that PostgreSQL shows for them.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use dovetail_common::{DovetailError, Result};

mod headline;
mod rank;
mod split;
mod stem;
mod turkish;

pub use headline::headline;
pub use rank::{rank, rank_cover};
pub use split::{split, Kind, Piece};

const MAX_POSITION: u32 = 16383;
const MAX_POSITIONS: usize = 255;
const MAX_LEXEME: usize = 2046;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Config {
    English,
    Turkish,
    Simple,
}

/// So many words are known with their stems, and only short ones.
const MAX_KNOWN: usize = 2048;
const MAX_KNOWN_LENGTH: usize = 32;

thread_local! {
    /// The stems of the last words, in English and in Turkish. Texts have the same words again and again.
    static STEMS: RefCell<[HashMap<String, String>; 2]> = RefCell::default();
}

static ENGLISH_STOPS: LazyLock<HashSet<&str>> = LazyLock::new(|| stem::STOP_WORDS.split_ascii_whitespace().collect());
static TURKISH_STOPS: LazyLock<HashSet<&str>> = LazyLock::new(|| turkish::STOP_WORDS.split_ascii_whitespace().collect());

impl Config {
    pub fn named(name: &str) -> Result<Config> {
        // Those that PostgreSQL has besides.
        const OTHERS: &str = "arabic armenian basque catalan danish dutch estonian finnish french german greek hindi hungarian \
            indonesian irish italian lithuanian nepali norwegian portuguese romanian russian serbian spanish swedish tamil \
            yiddish";
        match name.strip_prefix("pg_catalog.").unwrap_or(name) {
            "english" => Ok(Config::English),
            "turkish" => Ok(Config::Turkish),
            "simple" => Ok(Config::Simple),
            other if OTHERS.split_ascii_whitespace().any(|o| o == other) => {
                Err(DovetailError::unsupported(format!("the text search configuration \"{other}\"")))
            }
            other => Err(DovetailError::sql("42704", format!("text search configuration \"{other}\" does not exist"))),
        }
    }

    /// The numbers are those of PostgreSQL 18.
    pub fn oid(self) -> i64 {
        match self {
            Config::English => 13230,
            Config::Turkish => 13272,
            Config::Simple => 3748,
        }
    }

    pub fn of_oid(oid: i64) -> Result<Config> {
        [Config::English, Config::Turkish, Config::Simple].into_iter().find(|c| c.oid() == oid).ok_or_else(|| {
            DovetailError::sql("XX000", format!("cache lookup failed for text search configuration {oid}"))
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Config::English => "english",
            Config::Turkish => "turkish",
            Config::Simple => "simple",
        }
    }

    /// The words of a text with their places. The word is `None` if it is too common.
    fn words(self, text: &str) -> Vec<Option<String>> {
        let short = |p: &Piece| p.text.len() <= MAX_LEXEME;
        split(text).into_iter().filter(short).map(|p| self.lexeme(p.kind, &p.text)).collect()
    }

    fn lexeme(self, kind: Kind, word: &str) -> Option<String> {
        // One letter stays one: `İ` becomes `i`, without the dot that Unicode puts after it.
        let lower: String = word.chars().filter_map(|c| c.to_lowercase().next()).collect();
        let (stops, stem): (&HashSet<&str>, fn(&str) -> String) = match (self, kind) {
            (Config::English, Kind::Word | Kind::HyphenWord) => (&ENGLISH_STOPS, stem::stem),
            (Config::Turkish, Kind::Word | Kind::HyphenWord) => (&TURKISH_STOPS, turkish::stem),
            _ => return Some(lower),
        };
        if stops.contains(&lower[..]) {
            return None;
        }
        if lower.len() > MAX_KNOWN_LENGTH {
            return Some(stem(&lower));
        }
        Some(STEMS.with_borrow_mut(|known| {
            let known = &mut known[(self == Config::Turkish) as usize];
            if let Some(stem) = known.get(&lower) {
                return stem.clone();
            }
            if known.len() == MAX_KNOWN {
                known.clear();
            }
            let stem = stem(&lower);
            known.insert(lower, stem.clone());
            stem
        }))
    }
}

// ---------------------------------------------------------------------------------------------
// tsvector
// ---------------------------------------------------------------------------------------------

/// A place in the text and its weight, from 0 for `D` to 3 for `A`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub at: u16,
    pub weight: u8,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Lexeme {
    pub text: String,
    pub places: Vec<Place>,
}

/// The lexemes are sorted and different.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TsVector(pub Vec<Lexeme>);

pub fn weight(letter: char) -> Result<u8> {
    match letter.to_ascii_uppercase() {
        'A' => Ok(3),
        'B' => Ok(2),
        'C' => Ok(1),
        'D' => Ok(0),
        c => Err(DovetailError::sql("22023", format!("unrecognized weight: \"{c}\""))),
    }
}

fn quoted(text: &str, out: &mut String) {
    out.push('\'');
    for c in text.chars() {
        if matches!(c, '\'' | '\\') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
}

impl std::fmt::Display for TsVector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = String::new();
        for lexeme in &self.0 {
            if !out.is_empty() {
                out.push(' ');
            }
            quoted(&lexeme.text, &mut out);
            for (i, place) in lexeme.places.iter().enumerate() {
                out.push(if i == 0 { ':' } else { ',' });
                out.push_str(&place.at.to_string());
                if place.weight > 0 {
                    out.push([' ', 'C', 'B', 'A'][place.weight as usize]);
                }
            }
        }
        f.write_str(&out)
    }
}

impl TsVector {
    /// From lexemes in any order, of which some may be the same.
    fn new(mut all: Vec<Lexeme>) -> TsVector {
        all.sort_by(|a, b| a.text.cmp(&b.text));
        let mut out: Vec<Lexeme> = Vec::with_capacity(all.len());
        for lexeme in all {
            match out.last_mut() {
                Some(last) if last.text == lexeme.text => last.places.extend(lexeme.places),
                _ => out.push(lexeme),
            }
        }
        for lexeme in &mut out {
            // At the same place the highest weight counts.
            lexeme.places.sort_by(|a, b| a.at.cmp(&b.at).then(b.weight.cmp(&a.weight)));
            lexeme.places.dedup_by_key(|p| p.at);
            lexeme.places.truncate(MAX_POSITIONS);
        }
        TsVector(out)
    }

    pub fn parse(text: &str) -> Result<TsVector> {
        let error = || DovetailError::sql("42601", format!("syntax error in tsvector: \"{text}\""));
        let mut reader = Reader { text: text.chars().collect(), at: 0 };
        let mut all = vec![];
        while let Some(word) = reader.operand(Mode::Vector).map_err(|()| error())? {
            if word.is_empty() {
                return Err(error());
            }
            if word.len() > MAX_LEXEME {
                return Err(DovetailError::sql("54000", format!("word is too long ({} bytes, max {MAX_LEXEME} bytes)", word.len())));
            }
            let mut places = vec![];
            if reader.eat(':') {
                loop {
                    let start = reader.at;
                    let mut at: u32 = 0;
                    while let Some(digit) = reader.peek().and_then(|c| c.to_digit(10)) {
                        at = at.saturating_mul(10).saturating_add(digit);
                        reader.at += 1;
                    }
                    if start == reader.at {
                        return Err(error());
                    }
                    if at == 0 {
                        return Err(DovetailError::sql("42601", format!("wrong position info in tsvector: \"{text}\"")));
                    }
                    let mut place = Place { at: at.min(MAX_POSITION) as u16, weight: 0 };
                    if let Some(c) = reader.peek().filter(|c| "ABCDabcd*".contains(*c)) {
                        place.weight = weight(if c == '*' { 'A' } else { c })?;
                        reader.at += 1;
                    }
                    places.push(place);
                    match reader.peek() {
                        Some(',') => reader.at += 1,
                        None => break,
                        Some(c) if c.is_whitespace() => break,
                        _ => return Err(error()),
                    }
                }
            }
            all.push(Lexeme { text: word, places });
        }
        Ok(TsVector::new(all))
    }

    pub fn of_text(config: Config, text: &str) -> TsVector {
        TsVector::of_texts(config, [text])
    }

    /// Between two texts there is a gap, so that no phrase goes over it.
    pub fn of_texts<'t>(config: Config, texts: impl IntoIterator<Item = &'t str>) -> TsVector {
        let (mut all, mut at) = (vec![], 0u32);
        for text in texts {
            let before = all.len();
            for word in config.words(text) {
                at += 1;
                if let Some(text) = word {
                    all.push(Lexeme { text, places: vec![Place { at: at.min(MAX_POSITION) as u16, weight: 0 }] });
                }
            }
            if all.len() > before {
                at += 1;
            }
        }
        TsVector::new(all)
    }

    pub fn of_words(words: Vec<String>) -> TsVector {
        TsVector::new(words.into_iter().map(|text| Lexeme { text, places: vec![] }).collect())
    }

    /// `||`: the second one comes after the first.
    pub fn concat(mut self, other: TsVector) -> TsVector {
        let last = self.0.iter().flat_map(|l| &l.places).map(|p| p.at as u32).max().unwrap_or(0);
        for mut lexeme in other.0 {
            lexeme.places.iter_mut().for_each(|p| p.at = (p.at as u32 + last).min(MAX_POSITION) as u16);
            self.0.push(lexeme);
        }
        TsVector::new(self.0)
    }

    pub fn set_weight(mut self, weight: u8, only: Option<&[String]>) -> TsVector {
        for lexeme in self.0.iter_mut().filter(|l| only.is_none_or(|only| only.contains(&l.text))) {
            lexeme.places.iter_mut().for_each(|p| p.weight = weight);
        }
        self
    }

    pub fn strip(mut self) -> TsVector {
        self.0.iter_mut().for_each(|l| l.places.clear());
        self
    }

    /// Only the places with these weights.
    pub fn filter(mut self, weights: &[u8]) -> TsVector {
        self.0.iter_mut().for_each(|l| l.places.retain(|p| weights.contains(&p.weight)));
        self.0.retain(|l| !l.places.is_empty());
        self
    }

    /// The lexemes that an operand of a query stands for.
    fn found<'v>(&'v self, operand: &'v Operand) -> &'v [Lexeme] {
        let start = self.0.partition_point(|l| l.text < operand.text);
        let count = match operand.prefix {
            true => self.0[start..].iter().take_while(|l| l.text.starts_with(&operand.text)).count(),
            false => self.0.get(start).is_some_and(|l| l.text == operand.text) as usize,
        };
        &self.0[start..start + count]
    }
}

// ---------------------------------------------------------------------------------------------
// tsquery
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Operand {
    pub text: String,
    /// One bit for each allowed weight, 0 for all.
    pub weights: u8,
    pub prefix: bool,
}

impl Operand {
    fn allows(&self, weight: u8) -> bool {
        self.weights == 0 || self.weights >> weight & 1 == 1
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Value(Operand),
    Not(Box<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    /// `<n>`: the second so many places after the first
    Phrase(Box<Node>, Box<Node>, u16),
    /// The place of a word that is not searched for. Only while a query is made.
    Stop,
}

/// `None` for a query without words, which finds nothing.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TsQuery(pub Option<Node>);

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Vector,
    Query,
    Web,
}

struct Reader {
    text: Vec<char>,
    at: usize,
}

type Lex<T> = std::result::Result<T, ()>;

impl Reader {
    fn peek(&self) -> Option<char> {
        self.text.get(self.at).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        let is_next = self.peek() == Some(c);
        self.at += is_next as usize;
        is_next
    }

    fn skip_blanks(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }

    /// A word, or text in quotes. `None` at the end.
    fn operand(&mut self, mode: Mode) -> Lex<Option<String>> {
        self.skip_blanks();
        let mut out = String::new();
        let Some(first) = self.peek() else { return Ok(None) };
        if first == '\'' && mode != Mode::Web {
            self.at += 1;
            loop {
                let c = self.peek().ok_or(())?;
                self.at += 1;
                match c {
                    '\'' if !self.eat('\'') => return Ok(Some(out)),
                    '\\' => {
                        out.push(self.peek().ok_or(())?);
                        self.at += 1;
                    }
                    c => out.push(c),
                }
            }
        }
        while let Some(c) = self.peek() {
            let is_end = match c {
                ':' => !out.is_empty(),
                '!' | '&' | '|' | '(' | ')' | '<' => mode != Mode::Vector,
                '"' => mode == Mode::Web,
                c => c.is_whitespace(),
            };
            if is_end {
                break;
            }
            self.at += 1;
            if c == '\\' && mode != Mode::Web {
                out.push(self.peek().ok_or(())?);
                self.at += 1;
            } else {
                out.push(c);
            }
        }
        if out.is_empty() { Err(()) } else { Ok(Some(out)) }
    }
}

fn join(op: Join, left: Node, right: Node) -> Node {
    let (left, right) = (Box::new(left), Box::new(right));
    match op {
        Join::And => Node::And(left, right),
        Join::Or => Node::Or(left, right),
        Join::Phrase(n) => Node::Phrase(left, right, n),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Join {
    Or,
    And,
    Phrase(u16),
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Value(Node),
    Not,
    Open,
    Close,
    Join(Join),
}

/// Puts operators and operands together: `!` binds most, then `<->`, `&` and `|`.
struct Builder<'t> {
    tokens: &'t [Token],
    at: usize,
    depth: usize,
}

impl Builder<'_> {
    fn next(&mut self) -> Option<&Token> {
        self.at += 1;
        self.tokens.get(self.at - 1)
    }

    fn level(&mut self, level: usize) -> Lex<Node> {
        self.depth += 1;
        if self.depth > 2000 {
            return Err(());
        }
        let result = match level {
            3 => match self.next().cloned() {
                Some(Token::Value(node)) => Ok(node),
                Some(Token::Not) => self.level(3).map(|n| Node::Not(Box::new(n))),
                Some(Token::Open) => {
                    let inner = self.level(0)?;
                    if self.next() == Some(&Token::Close) { Ok(inner) } else { Err(()) }
                }
                _ => Err(()),
            },
            _ => {
                let mut left = self.level(level + 1)?;
                while let Some(Token::Join(op)) = self.tokens.get(self.at) {
                    let op = *op;
                    if level != match op { Join::Or => 0, Join::And => 1, Join::Phrase(_) => 2 } {
                        break;
                    }
                    self.at += 1;
                    left = join(op, left, self.level(level + 1)?);
                }
                Ok(left)
            }
        };
        self.depth -= 1;
        result
    }
}

/// The words of an operand, one after the other by `op`, with [`Node::Stop`] for those that are left out.
fn morph(config: Config, text: &str, op: Join, weights: u8, prefix: bool) -> Node {
    let mut whole: Option<Node> = None;
    // A common word at the start or the end leaves no gap.
    let words = config.words(text);
    let known = |w: &Option<String>| w.is_some();
    let (Some(first), Some(last)) = (words.iter().position(known), words.iter().rposition(known)) else { return Node::Stop };
    for word in words.into_iter().take(last + 1).skip(first) {
        let one = word.map_or(Node::Stop, |text| Node::Value(Operand { text, weights, prefix }));
        whole = Some(match whole {
            Some(before) => join(op, before, one),
            None => one,
        });
    }
    whole.unwrap_or(Node::Stop)
}

/// Removes the places of words that are left out. The numbers are what the distance of a phrase before
/// and after the node grows by.
fn clean(node: Node) -> (Option<Node>, u16, u16) {
    let (op, left, right) = match node {
        Node::Stop => return (None, 0, 0),
        Node::Value(_) => return (Some(node), 0, 0),
        Node::Not(inner) => {
            let (inner, before, after) = clean(*inner);
            return (inner.map(|n| Node::Not(Box::new(n))), before, after);
        }
        Node::And(l, r) => (Join::And, l, r),
        Node::Or(l, r) => (Join::Or, l, r),
        Node::Phrase(l, r, n) => (Join::Phrase(n), l, r),
    };
    let ((left, l_before, l_after), (right, r_before, r_after)) = (clean(*left), clean(*right));
    let distance = if let Join::Phrase(n) = op { Some(n) } else { None };
    match (left, right, distance) {
        (None, None, Some(n)) => (None, l_before + n + r_before, l_before + n + r_before),
        (None, None, None) => (None, l_before.max(r_before), l_before.max(r_before)),
        (None, right, Some(n)) => (right, l_before + n + r_before, r_after),
        (None, right, None) => (right, r_before, r_after),
        (left, None, Some(n)) => (left, l_before, l_after + n + r_after),
        (left, None, None) => (left, l_before, l_after),
        (Some(l), Some(r), Some(n)) => (Some(join(Join::Phrase(n + l_after + r_before), l, r)), l_before, r_after),
        (Some(l), Some(r), None) => (Some(join(op, l, r)), 0, 0),
    }
}

impl TsQuery {
    fn build(tokens: &[Token], text: &str) -> Result<TsQuery> {
        if tokens.is_empty() {
            return Ok(TsQuery(None));
        }
        let error = || DovetailError::sql("42601", format!("syntax error in tsquery: \"{text}\""));
        let mut builder = Builder { tokens, at: 0, depth: 0 };
        let node = builder.level(0).map_err(|()| error())?;
        if builder.at != tokens.len() {
            return Err(error());
        }
        Ok(TsQuery(clean(node).0))
    }

    /// `config` for `to_tsquery`, which makes lexemes of the words.
    pub fn parse(text: &str, config: Option<Config>) -> Result<TsQuery> {
        let error = || DovetailError::sql("42601", format!("syntax error in tsquery: \"{text}\""));
        let mut reader = Reader { text: text.chars().collect(), at: 0 };
        let mut tokens = vec![];
        loop {
            reader.skip_blanks();
            let after_value = matches!(tokens.last(), Some(Token::Value(_) | Token::Close));
            let Some(c) = reader.peek() else { break };
            let token = match c {
                '!' => Token::Not,
                '(' => Token::Open,
                ')' => Token::Close,
                '&' => Token::Join(Join::And),
                '|' => Token::Join(Join::Or),
                '<' if after_value => {
                    let rest: String = reader.text[reader.at + 1..].iter().take_while(|c| **c != '>').collect();
                    let distance = if rest == "-" { Some(1) } else { rest.parse::<u32>().ok() };
                    reader.at += rest.chars().count() + 1;
                    if reader.peek() != Some('>') {
                        return Err(error());
                    }
                    match distance {
                        Some(n) if n <= MAX_POSITION + 1 => Token::Join(Join::Phrase(n as u16)),
                        Some(_) => {
                            let message = "distance in phrase operator must be an integer value between zero and 16384 inclusive";
                            return Err(DovetailError::sql("22023", message));
                        }
                        None => return Err(error()),
                    }
                }
                _ if after_value => return Err(error()),
                _ => {
                    let word = reader.operand(Mode::Query).map_err(|()| error())?.ok_or_else(error)?;
                    let (mut weights, mut prefix) = (0, false);
                    if reader.eat(':') {
                        while let Some(c) = reader.peek() {
                            match c {
                                '*' => prefix = true,
                                'a'..='d' | 'A'..='D' => weights |= 1 << weight(c)?,
                                _ => break,
                            }
                            reader.at += 1;
                        }
                    }
                    if word.len() > MAX_LEXEME {
                        return Err(DovetailError::sql("54000", format!("word is too long in tsquery: \"{text}\"")));
                    }
                    let node = match config {
                        Some(config) => morph(config, &word, Join::Phrase(1), weights, prefix),
                        None if word.is_empty() => return Err(error()),
                        None => Node::Value(Operand { text: word, weights, prefix }),
                    };
                    tokens.push(Token::Value(node));
                    continue;
                }
            };
            reader.at += 1;
            tokens.push(token);
        }
        TsQuery::build(&tokens, text)
    }

    pub fn plain(config: Config, text: &str) -> TsQuery {
        TsQuery(clean(morph(config, text, Join::And, 0, false)).0)
    }

    pub fn phrase(config: Config, text: &str) -> TsQuery {
        TsQuery(clean(morph(config, text, Join::Phrase(1), 0, false)).0)
    }

    /// `"a phrase" or word -without`, which is never an error.
    pub fn web(config: Config, text: &str) -> Result<TsQuery> {
        let mut reader = Reader { text: text.chars().collect(), at: 0 };
        let mut tokens = vec![];
        let value = |text: &str| Token::Value(morph(config, text, Join::Phrase(1), 0, false));
        loop {
            reader.skip_blanks();
            let after_value = matches!(tokens.last(), Some(Token::Value(_)));
            let Some(c) = reader.peek() else {
                if !after_value && !tokens.is_empty() {
                    tokens.push(Token::Value(Node::Stop));
                }
                break;
            };
            if after_value {
                let is_or = reader.is_or();
                reader.at += if is_or { 2 } else { 0 };
                tokens.push(Token::Join(if is_or { Join::Or } else { Join::And }));
                continue;
            }
            match c {
                '-' => {
                    reader.at += 1;
                    tokens.push(Token::Not);
                }
                '"' => {
                    reader.at += 1;
                    let phrase: String = reader.text[reader.at..].iter().take_while(|c| **c != '"').collect();
                    reader.at += phrase.chars().count() + 1;
                    tokens.push(value(&phrase));
                }
                '!' | '&' | '|' | '(' | ')' | '<' => reader.at += 1,
                _ => match reader.operand(Mode::Web) {
                    Ok(Some(word)) => tokens.push(value(&word)),
                    _ => reader.at += 1,
                },
            }
        }
        TsQuery::build(&tokens, text)
    }

    /// Combines two queries. One without words changes nothing.
    pub fn and(self, other: TsQuery) -> TsQuery {
        self.joined(Join::And, other)
    }

    pub fn or(self, other: TsQuery) -> TsQuery {
        self.joined(Join::Or, other)
    }

    pub fn then(self, other: TsQuery, distance: u16) -> TsQuery {
        self.joined(Join::Phrase(distance), other)
    }

    fn joined(self, op: Join, other: TsQuery) -> TsQuery {
        TsQuery(match (self.0, other.0) {
            (Some(a), Some(b)) => Some(join(op, a, b)),
            (a, b) => a.or(b),
        })
    }

    pub fn not(self) -> TsQuery {
        TsQuery(self.0.map(|n| Node::Not(Box::new(n))))
    }

    /// `querytree`: the part of the query that an index can answer, `T` if there is none.
    pub fn indexable(&self) -> String {
        fn part(node: &Node) -> Option<Node> {
            match node {
                Node::Value(_) => Some(node.clone()),
                Node::Not(_) | Node::Stop => None,
                Node::Or(l, r) => Some(join(Join::Or, part(l)?, part(r)?)),
                Node::And(l, r) | Node::Phrase(l, r, _) => match (part(l), part(r)) {
                    (Some(l), Some(r)) => Some(join(if let Node::Phrase(_, _, n) = node { Join::Phrase(*n) } else { Join::And }, l, r)),
                    (l, r) => l.or(r),
                },
            }
        }
        match &self.0 {
            None => String::new(),
            Some(node) => part(node).map_or_else(|| "T".into(), |n| TsQuery(Some(n)).to_string()),
        }
    }

    /// Rows that may match, in order, if `find` gives those with a word. `None` if every row may.
    pub fn candidates(&self, find: &mut dyn FnMut(&Operand) -> Result<Vec<i64>>) -> Result<Option<Vec<i64>>> {
        type Find<'f> = &'f mut dyn FnMut(&Operand) -> Result<Vec<i64>>;
        fn rows(node: &Node, find: Find) -> Result<Option<Vec<i64>>> {
            Ok(match node {
                Node::Value(operand) => Some(find(operand)?),
                Node::Not(_) | Node::Stop => None,
                Node::And(l, r) | Node::Phrase(l, r, _) => match (rows(l, find)?, rows(r, find)?) {
                    (Some(mut l), Some(r)) => {
                        l.retain(|row| r.binary_search(row).is_ok());
                        Some(l)
                    }
                    (l, r) => l.or(r),
                },
                Node::Or(l, r) => match (rows(l, find)?, rows(r, find)?) {
                    (Some(mut l), Some(r)) => {
                        l.extend(r);
                        l.sort_unstable();
                        l.dedup();
                        Some(l)
                    }
                    _ => None,
                },
            })
        }
        self.0.as_ref().map_or(Ok(Some(vec![])), |node| rows(node, find))
    }

    /// If `candidates` gives only rows that match, when `find` does. The index does not know the places
    /// and weights of words, and only the beginning of very long ones.
    pub fn is_exact(&self) -> bool {
        fn check(node: &Node) -> bool {
            match node {
                Node::Value(o) => o.weights == 0 && o.text.len() < 1000,
                Node::And(l, r) | Node::Or(l, r) => check(l) && check(r),
                Node::Not(_) | Node::Phrase(..) | Node::Stop => false,
            }
        }
        self.0.as_ref().is_none_or(check)
    }

    /// If an index on the words is of no help.
    pub fn needs_all_rows(&self) -> bool {
        matches!(self.candidates(&mut |_| Ok(vec![])), Ok(None))
    }

    pub fn node_count(&self) -> usize {
        fn count(node: &Node) -> usize {
            match node {
                Node::Value(_) | Node::Stop => 1,
                Node::Not(n) => 1 + count(n),
                Node::And(l, r) | Node::Or(l, r) | Node::Phrase(l, r, _) => 1 + count(l) + count(r),
            }
        }
        self.0.as_ref().map_or(0, count)
    }

    /// The words of the query, in its order.
    pub fn operands(&self) -> Vec<&Operand> {
        fn add<'n>(node: &'n Node, out: &mut Vec<&'n Operand>) {
            match node {
                Node::Value(o) => out.push(o),
                Node::Stop => {}
                Node::Not(n) => add(n, out),
                Node::And(l, r) | Node::Or(l, r) | Node::Phrase(l, r, _) => {
                    add(l, out);
                    add(r, out);
                }
            }
        }
        let mut out = vec![];
        if let Some(node) = &self.0 {
            add(node, &mut out);
        }
        out
    }

    pub fn matches(&self, vector: &TsVector) -> bool {
        let places = |operand: &Operand| {
            let found = vector.found(operand);
            let fits = |l: &&Lexeme| operand.weights == 0 || l.places.is_empty() || l.places.iter().any(|p| operand.allows(p.weight));
            let mut places: Vec<u16> =
                found.iter().flat_map(|l| &l.places).filter(|p| operand.allows(p.weight)).map(|p| p.at).collect();
            if found.len() > 1 {
                places.sort_unstable();
                places.dedup();
            }
            (found.iter().any(|l| fits(&l)), places)
        };
        self.0.as_ref().is_some_and(|node| holds(node, &places))
    }
}

/// Whether a word is there, and its places.
type Places<'p> = &'p dyn Fn(&Operand) -> (bool, Vec<u16>);

fn holds(node: &Node, places: Places) -> bool {
    match node {
        Node::Value(operand) => places(operand).0,
        Node::Stop => false,
        Node::Not(n) => !holds(n, places),
        Node::And(l, r) => holds(l, places) && holds(r, places),
        Node::Or(l, r) => holds(l, places) || holds(r, places),
        Node::Phrase(..) => ends(node, places).is_some(),
    }
}

/// Where a part of a phrase ends.
struct Ends {
    at: Vec<u16>,
    /// Everywhere but at these places
    negated: bool,
    width: u16,
}

/// `None` if the part is nowhere.
fn ends(node: &Node, places: Places) -> Option<Ends> {
    let nowhere = || Ends { at: vec![], negated: false, width: 0 };
    match node {
        Node::Stop => None,
        Node::Value(operand) => {
            let (_, at) = places(operand);
            (!at.is_empty()).then_some(Ends { at, negated: false, width: 0 })
        }
        Node::Not(inner) => match ends(inner, places) {
            None => Some(Ends { at: vec![], negated: true, width: 0 }),
            Some(found) if !found.at.is_empty() => Some(Ends { negated: !found.negated, ..found }),
            Some(_) => None,
        },
        Node::Or(l, r) => {
            let (l, r) = (ends(l, places), ends(r, places));
            if l.is_none() && r.is_none() {
                return None;
            }
            let (l, r) = (l.unwrap_or_else(nowhere), r.unwrap_or_else(nowhere));
            let width = l.width.max(r.width);
            let (a, b) = (width - l.width, width - r.width);
            let (emit, negated) = match (l.negated, r.negated) {
                (true, true) => ((false, true, false), true),
                (true, false) => ((true, false, false), true),
                (false, true) => ((false, false, true), true),
                (false, false) => ((true, true, true), false),
            };
            merged(&l, &r, a, b, emit, negated, width)
        }
        Node::And(l, r) | Node::Phrase(l, r, _) => {
            let l = ends(l, places)?;
            let r = ends(r, places)?;
            let (a, b, width) = match node {
                Node::Phrase(_, _, n) => (n + r.width, 0, n + l.width + r.width),
                _ => {
                    let width = l.width.max(r.width);
                    (width - l.width, width - r.width, width)
                }
            };
            let (emit, negated) = match (l.negated, r.negated) {
                (true, true) => ((true, true, true), true),
                (true, false) => ((false, false, true), false),
                (false, true) => ((true, false, false), false),
                (false, false) => ((false, true, false), false),
            };
            merged(&l, &r, a, b, emit, negated, width)
        }
    }
}

/// Merges places that are moved by `a` and `b`. `emit` says whether to keep those only left, on both
/// sides, and only right.
fn merged(l: &Ends, r: &Ends, a: u16, b: u16, emit: (bool, bool, bool), negated: bool, width: u16) -> Option<Ends> {
    let left: Vec<u32> = l.at.iter().map(|p| *p as u32 + a as u32).collect();
    let right: Vec<u32> = r.at.iter().map(|p| *p as u32 + b as u32).collect();
    let (mut i, mut j, mut at) = (0, 0, vec![]);
    while i < left.len() || j < right.len() {
        let (x, y) = (left.get(i).copied().unwrap_or(u32::MAX), right.get(j).copied().unwrap_or(u32::MAX));
        let keep = match x.cmp(&y) {
            std::cmp::Ordering::Less => emit.0,
            std::cmp::Ordering::Equal => emit.1,
            std::cmp::Ordering::Greater => emit.2,
        };
        i += (x <= y) as usize;
        j += (y <= x) as usize;
        if keep {
            at.push(x.min(y).min(u16::MAX as u32) as u16);
        }
    }
    (negated || !at.is_empty()).then_some(Ends { at, negated, width })
}

impl Reader {
    /// If the word `or` comes next, and something after it.
    fn is_or(&self) -> bool {
        let [o, r, rest @ ..] = &self.text[self.at..] else { return false };
        if !o.eq_ignore_ascii_case(&'o') || !r.eq_ignore_ascii_case(&'r') {
            return false;
        }
        match rest.first() {
            Some(c) if matches!(c, '-' | '_') || c.is_alphanumeric() => false,
            _ => rest.iter().any(|c| !c.is_whitespace()),
        }
    }
}

impl std::fmt::Display for TsQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = String::new();
        if let Some(node) = &self.0 {
            show(node, 0, false, &mut out);
        }
        f.write_str(&out)
    }
}

fn show(node: &Node, outer: u8, right_of_phrase: bool, out: &mut String) {
    let (own, l, r, op) = match node {
        Node::Stop => return,
        Node::Value(operand) => {
            quoted(&operand.text, out);
            if operand.prefix || operand.weights > 0 {
                out.push(':');
            }
            if operand.prefix {
                out.push('*');
            }
            (0..4).rev().filter(|w| operand.weights >> w & 1 == 1).for_each(|w| out.push(['D', 'C', 'B', 'A'][w as usize]));
            return;
        }
        Node::Not(inner) => {
            out.push('!');
            return show(inner, 4, false, out);
        }
        Node::Or(l, r) => (1, l, r, " | ".to_owned()),
        Node::And(l, r) => (2, l, r, " & ".to_owned()),
        Node::Phrase(l, r, 1) => (3, l, r, " <-> ".to_owned()),
        Node::Phrase(l, r, n) => (3, l, r, format!(" <{n}> ")),
    };
    let in_brackets = own < outer || (own == 3 && right_of_phrase);
    if in_brackets {
        out.push_str("( ");
    }
    show(l, own, false, out);
    out.push_str(&op);
    show(r, own, own == 3, out);
    if in_brackets {
        out.push_str(" )");
    }
}
