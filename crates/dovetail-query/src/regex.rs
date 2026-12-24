//! PostgreSQL's regular expressions. A match starts as early as possible and is then as long as
//! possible, or as short as possible if the first quantifier is a lazy one. The time does not grow
//! exponentially with the text, except with back references, where the work is limited.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use dovetail_common::{check_query_canceled, DovetailError, Result};

fn error(message: &str) -> DovetailError {
    DovetailError::sql("2201B", format!("invalid regular expression: {message}"))
}

#[derive(Debug, Clone)]
enum Item {
    Range(char, char),
    Class(&'static str, bool),
}

#[derive(Debug, Clone)]
struct Set {
    items: Vec<Item>,
    negated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Assert {
    TextStart,
    TextEnd,
    LineStart,
    LineEnd,
    WordStart,
    WordEnd,
    WordBoundary,
    NoWordBoundary,
}

#[derive(Debug, Clone)]
enum Ast {
    Empty,
    Char(char),
    Set(Set),
    Assert(Assert),
    Group(Box<Ast>, Option<usize>),
    BackRef(usize),
    Look { ast: Box<Ast>, ahead: bool, negated: bool },
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat { ast: Box<Ast>, min: usize, max: Option<usize>, lazy: bool },
}

#[derive(Debug)]
enum Inst {
    Char(char),
    Set(Set),
    Assert(Assert),
    Save(usize),
    BackRef(usize),
    Look { program: Vec<Inst>, ahead: bool, negated: bool },
    /// The first way is tried first.
    Split(usize, usize),
    Jump(usize),
    Match,
}

/// More instructions than any sensible expression needs.
const MAX_PROGRAM: usize = 50_000;
const MAX_REPEAT: usize = 255;
const MAX_NESTING: usize = 100;
/// Steps of a match with back references.
const MAX_STEPS: usize = 5_000_000;

#[derive(Debug)]
pub struct Regex {
    program: Vec<Inst>,
    pub groups: usize,
    fold: bool,
    lazy: bool,
    back_refs: bool,
}

/// Start and end of the match and of every group, in characters.
pub type Captures = Vec<Option<(usize, usize)>>;

struct Parser {
    chars: Vec<char>,
    at: usize,
    groups: usize,
    depth: usize,
    back_refs: bool,
    /// `n`: `.` and `[^a]` do not match a line break, `^` and `$` match around one.
    lines: bool,
    dot_lines: bool,
    extended: bool,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        let found = self.peek() == Some(c);
        self.at += found as usize;
        found
    }

    fn eat_str(&mut self, s: &str) -> bool {
        let found = s.chars().enumerate().all(|(i, c)| self.chars.get(self.at + i) == Some(&c));
        if found {
            self.at += s.chars().count();
        }
        found
    }

    fn skip_comments(&mut self) {
        while self.extended {
            match self.peek() {
                Some(c) if c.is_whitespace() => self.at += 1,
                Some('#') => while self.peek().is_some_and(|c| c != '\n') { self.at += 1 },
                _ => break,
            }
        }
    }

    fn alternation(&mut self) -> Result<Ast> {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return Err(error("nesting is too deep"));
        }
        let mut branches = vec![self.branch()?];
        while self.eat('|') {
            branches.push(self.branch()?);
        }
        self.depth -= 1;
        Ok(if branches.len() == 1 { branches.pop().unwrap() } else { Ast::Alt(branches) })
    }

    fn branch(&mut self) -> Result<Ast> {
        let mut parts = vec![];
        loop {
            self.skip_comments();
            match self.peek() {
                None | Some('|') => break,
                Some(')') if self.depth > 1 => break,
                _ => {}
            }
            let atom = self.atom()?;
            self.skip_comments();
            parts.push(self.quantified(atom)?);
        }
        Ok(match parts.len() {
            0 => Ast::Empty,
            1 => parts.pop().unwrap(),
            _ => Ast::Concat(parts),
        })
    }

    fn quantified(&mut self, atom: Ast) -> Result<Ast> {
        let (min, max) = match self.peek() {
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('?') => (0, Some(1)),
            Some('{') if self.chars.get(self.at + 1).is_some_and(|c| c.is_ascii_digit()) => {
                self.at += 1;
                let min = self.number()?;
                let max = if !self.eat(',') {
                    Some(min)
                } else if self.peek() == Some('}') {
                    None
                } else {
                    Some(self.number()?)
                };
                if self.peek() != Some('}') || max.is_some_and(|max| max < min) {
                    return Err(error("invalid repetition count(s)"));
                }
                (min, max)
            }
            _ => return Ok(atom),
        };
        self.at += 1;
        if matches!(atom, Ast::Assert(_) | Ast::Look { .. }) {
            return Err(error("quantifier operand invalid"));
        }
        let lazy = self.eat('?');
        self.skip_comments();
        let again = matches!(self.peek(), Some('*' | '+' | '?'));
        if again {
            return Err(error("quantifier operand invalid"));
        }
        Ok(Ast::Repeat { ast: Box::new(atom), min, max, lazy })
    }

    fn number(&mut self) -> Result<usize> {
        let mut n = None;
        while let Some(digit) = self.peek().and_then(|c| c.to_digit(10)) {
            n = Some(n.unwrap_or(0) * 10 + digit as usize);
            self.at += 1;
            if n > Some(MAX_REPEAT) {
                break;
            }
        }
        n.filter(|n| *n <= MAX_REPEAT).ok_or_else(|| error("invalid repetition count(s)"))
    }

    fn atom(&mut self) -> Result<Ast> {
        let c = self.peek().unwrap();
        self.at += 1;
        Ok(match c {
            '^' if self.lines => Ast::Assert(Assert::LineStart),
            '^' => Ast::Assert(Assert::TextStart),
            '$' if self.lines => Ast::Assert(Assert::LineEnd),
            '$' => Ast::Assert(Assert::TextEnd),
            '.' if self.dot_lines => Ast::Set(Set { items: vec![], negated: true }),
            '.' => Ast::Set(Set { items: vec![Item::Range('\n', '\n')], negated: true }),
            '*' | '+' | '?' => return Err(error("quantifier operand invalid")),
            '{' if self.peek().is_some_and(|c| c.is_ascii_digit()) => {
                return Err(error("quantifier operand invalid"));
            }
            ')' => return Err(error("parentheses () not balanced")),
            '(' => return self.group(),
            '[' => self.bracket()?,
            '\\' => self.escape()?,
            c => Ast::Char(c),
        })
    }

    fn group(&mut self) -> Result<Ast> {
        let look = |ahead, negated| Some((ahead, negated));
        let mut number = None;
        let kind = if self.eat_str("?:") {
            None
        } else if self.eat_str("?=") {
            look(true, false)
        } else if self.eat_str("?!") {
            look(true, true)
        } else if self.eat_str("?<=") {
            look(false, false)
        } else if self.eat_str("?<!") {
            look(false, true)
        } else if self.peek() == Some('?') {
            return Err(error("invalid embedded option or quantifier operand"));
        } else {
            self.groups += 1;
            number = Some(self.groups);
            None
        };
        let ast = Box::new(self.alternation()?);
        if !self.eat(')') {
            return Err(error("parentheses () not balanced"));
        }
        Ok(match kind {
            Some((ahead, negated)) => Ast::Look { ast, ahead, negated },
            None => Ast::Group(ast, number),
        })
    }

    fn hex(&mut self, digits: usize) -> Result<char> {
        let mut n = 0;
        for _ in 0..digits {
            let digit = self.peek().and_then(|c| c.to_digit(16));
            n = n * 16 + digit.ok_or_else(|| error("invalid escape \\ sequence"))?;
            self.at += 1;
        }
        char::from_u32(n).ok_or_else(|| error("invalid escape \\ sequence"))
    }

    fn class_escape(c: char) -> Option<Item> {
        Some(match c {
            'd' => Item::Class("digit", false),
            'D' => Item::Class("digit", true),
            'w' => Item::Class("word", false),
            'W' => Item::Class("word", true),
            's' => Item::Class("space", false),
            'S' => Item::Class("space", true),
            _ => return None,
        })
    }

    fn escape(&mut self) -> Result<Ast> {
        let c = self.peek().ok_or_else(|| error("invalid escape \\ sequence"))?;
        self.at += 1;
        if let Some(item) = Self::class_escape(c) {
            return Ok(Ast::Set(Set { items: vec![item], negated: false }));
        }
        Ok(match c {
            'A' => Ast::Assert(Assert::TextStart),
            'Z' => Ast::Assert(Assert::TextEnd),
            'm' => Ast::Assert(Assert::WordStart),
            'M' => Ast::Assert(Assert::WordEnd),
            'y' => Ast::Assert(Assert::WordBoundary),
            'Y' => Ast::Assert(Assert::NoWordBoundary),
            '1'..='9' => {
                let n = c as usize - '0' as usize;
                if n > self.groups {
                    return Err(error("invalid backreference number"));
                }
                self.back_refs = true;
                Ast::BackRef(n)
            }
            c => Ast::Char(self.char_escape(c)?),
        })
    }

    fn char_escape(&mut self, c: char) -> Result<char> {
        Ok(match c {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'f' => '\x0c',
            'v' => '\x0b',
            'a' => '\x07',
            'b' => '\x08',
            'e' => '\x1b',
            'B' => '\\',
            '0' => '\0',
            'x' => {
                let mut n = 0;
                while let Some(digit) = self.peek().and_then(|c| c.to_digit(16)).filter(|_| n < 0x0fff_ffff) {
                    n = n * 16 + digit;
                    self.at += 1;
                }
                char::from_u32(n).ok_or_else(|| error("invalid escape \\ sequence"))?
            }
            'u' => self.hex(4)?,
            'U' => self.hex(8)?,
            c if c.is_ascii_alphanumeric() => return Err(error("invalid escape \\ sequence")),
            c => c,
        })
    }

    fn bracket(&mut self) -> Result<Ast> {
        let unbalanced = || error("brackets [] not balanced");
        let negated = self.eat('^');
        let mut items = vec![];
        let mut first = true;
        loop {
            let c = self.peek().ok_or_else(unbalanced)?;
            self.at += 1;
            if c == ']' && !first {
                break;
            }
            first = false;
            if c == '[' && self.eat(':') {
                let mut name = String::new();
                while !self.eat_str(":]") {
                    name.push(self.peek().ok_or_else(unbalanced)?);
                    self.at += 1;
                }
                let names = ["alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space", "upper", "xdigit", "word"];
                let name = names.iter().find(|n| **n == name).ok_or_else(|| error("invalid character class"))?;
                items.push(Item::Class(name, false));
                continue;
            }
            if c == '\\' {
                let next = self.peek().ok_or_else(unbalanced)?;
                if let Some(item) = Self::class_escape(next) {
                    self.at += 1;
                    items.push(item);
                    continue;
                }
            }
            let low = self.bracket_char(c)?;
            if self.peek() == Some('-') && self.chars.get(self.at + 1).is_some_and(|c| *c != ']') {
                self.at += 1;
                let c = self.peek().ok_or_else(unbalanced)?;
                self.at += 1;
                let high = self.bracket_char(c)?;
                if high < low {
                    return Err(error("invalid character range"));
                }
                items.push(Item::Range(low, high));
            } else {
                items.push(Item::Range(low, low));
            }
        }
        if negated && self.lines {
            items.push(Item::Range('\n', '\n'));
        }
        Ok(Ast::Set(Set { items, negated }))
    }

    fn bracket_char(&mut self, c: char) -> Result<char> {
        if c == '[' && matches!(self.peek(), Some('.' | '=')) {
            let end = self.peek().unwrap();
            let c = self.chars.get(self.at + 1).copied();
            self.at += 2;
            if !self.eat(end) || !self.eat(']') {
                return Err(error("invalid collating element"));
            }
            return c.ok_or_else(|| error("invalid collating element"));
        }
        if c == '\\' {
            let c = self.peek().ok_or_else(|| error("brackets [] not balanced"))?;
            self.at += 1;
            return self.char_escape(c);
        }
        Ok(c)
    }
}

/// Whether the expression prefers short matches: the first quantifier decides, `|` makes it greedy.
fn is_lazy(ast: &Ast) -> Option<bool> {
    match ast {
        Ast::Repeat { lazy, min, max, .. } if Some(*min) != *max => Some(*lazy),
        Ast::Repeat { ast, .. } | Ast::Group(ast, _) => is_lazy(ast),
        Ast::Concat(parts) => parts.iter().find_map(is_lazy),
        Ast::Alt(_) => Some(false),
        _ => None,
    }
}

fn compile(ast: &Ast, out: &mut Vec<Inst>) -> Result<()> {
    if out.len() > MAX_PROGRAM {
        return Err(error("regular expression is too complex"));
    }
    match ast {
        Ast::Empty => {}
        Ast::Char(c) => out.push(Inst::Char(*c)),
        Ast::Set(set) => out.push(Inst::Set(set.clone())),
        Ast::Assert(assert) => out.push(Inst::Assert(*assert)),
        Ast::BackRef(n) => out.push(Inst::BackRef(*n)),
        Ast::Group(ast, None) => compile(ast, out)?,
        Ast::Group(ast, Some(n)) => {
            out.push(Inst::Save(n * 2));
            compile(ast, out)?;
            out.push(Inst::Save(n * 2 + 1));
        }
        Ast::Look { ast, ahead, negated } => {
            let mut program = vec![];
            compile(ast, &mut program)?;
            program.push(Inst::Match);
            out.push(Inst::Look { program, ahead: *ahead, negated: *negated });
        }
        Ast::Concat(parts) => {
            for part in parts {
                compile(part, out)?;
            }
        }
        Ast::Alt(branches) => {
            let mut jumps = vec![];
            for (i, branch) in branches.iter().enumerate() {
                if i + 1 == branches.len() {
                    compile(branch, out)?;
                    break;
                }
                let split = out.len();
                out.push(Inst::Match);
                compile(branch, out)?;
                jumps.push(out.len());
                out.push(Inst::Match);
                out[split] = Inst::Split(split + 1, out.len());
            }
            for jump in jumps {
                out[jump] = Inst::Jump(out.len());
            }
        }
        Ast::Repeat { ast, min, max, lazy } => {
            let split = |to, next| if *lazy { Inst::Split(next, to) } else { Inst::Split(to, next) };
            for _ in 0..*min {
                compile(ast, out)?;
            }
            match max {
                None => {
                    let start = out.len();
                    out.push(Inst::Match);
                    compile(ast, out)?;
                    out.push(Inst::Jump(start));
                    out[start] = split(start + 1, out.len());
                }
                Some(max) => {
                    let mut splits = vec![];
                    for _ in *min..*max {
                        splits.push(out.len());
                        out.push(Inst::Match);
                        compile(ast, out)?;
                    }
                    for at in splits {
                        out[at] = split(at + 1, out.len());
                    }
                }
            }
        }
    }
    Ok(())
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn in_class(c: char, class: &str) -> bool {
    match class {
        "alnum" => c.is_alphanumeric(),
        "alpha" => c.is_alphabetic(),
        "blank" => c == ' ' || c == '\t',
        "cntrl" => c.is_control(),
        "digit" => c.is_ascii_digit(),
        "graph" => !c.is_control() && !c.is_whitespace(),
        "lower" => c.is_lowercase(),
        "print" => !c.is_control(),
        "punct" => c.is_ascii_punctuation(),
        "space" => c.is_whitespace(),
        "upper" => c.is_uppercase(),
        "xdigit" => c.is_ascii_hexdigit(),
        _ => is_word(c),
    }
}

/// Lower case if that is a single character.
pub fn fold_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        // `İ`, whose lower case is an `i` with a dot.
        (Some(l), Some('\u{307}')) => l,
        _ => c,
    }
}

impl Set {
    fn matches(&self, c: char, fold: bool) -> bool {
        let one = |c: char| {
            self.items.iter().any(|item| match item {
                Item::Range(low, high) => (*low..=*high).contains(&c),
                Item::Class(name, negated) => in_class(c, name) != *negated,
            })
        };
        let found = one(c) || (fold && (one(fold_char(c)) || c.to_uppercase().next().is_some_and(one)));
        found != self.negated
    }
}

/// The positions in the program that are reached at one position in the text.
struct Threads {
    list: Vec<usize>,
    seen: Vec<bool>,
}

impl Threads {
    fn new(len: usize) -> Threads {
        Threads { list: vec![], seen: vec![false; len] }
    }

    fn clear(&mut self) {
        self.list.clear();
        self.seen.fill(false);
    }
}

struct Matcher<'a> {
    text: &'a [char],
    fold: bool,
}

impl Matcher<'_> {
    fn assert(&self, assert: Assert, at: usize) -> bool {
        let text = self.text;
        let before = at > 0 && is_word(text[at - 1]);
        let after = at < text.len() && is_word(text[at]);
        match assert {
            Assert::TextStart => at == 0,
            Assert::TextEnd => at == text.len(),
            Assert::LineStart => at == 0 || text[at - 1] == '\n',
            Assert::LineEnd => at == text.len() || text[at] == '\n',
            Assert::WordStart => !before && after,
            Assert::WordEnd => before && !after,
            Assert::WordBoundary => before != after,
            Assert::NoWordBoundary => before == after,
        }
    }

    fn same(&self, a: char, b: char) -> bool {
        a == b || (self.fold && fold_char(a) == fold_char(b))
    }

    fn look(&self, program: &[Inst], ahead: bool, at: usize) -> bool {
        if ahead {
            return self.longest(program, at, true).is_some();
        }
        (0..=at).any(|start| self.reaches(program, start, at))
    }

    fn add(&self, program: &[Inst], pc: usize, at: usize, threads: &mut Threads) {
        let mut stack = vec![pc];
        while let Some(pc) = stack.pop() {
            if std::mem::replace(&mut threads.seen[pc], true) {
                continue;
            }
            match &program[pc] {
                Inst::Jump(to) => stack.push(*to),
                Inst::Split(a, b) => stack.extend([*b, *a]),
                Inst::Save(_) => stack.push(pc + 1),
                Inst::Assert(assert) => {
                    if self.assert(*assert, at) {
                        stack.push(pc + 1);
                    }
                }
                Inst::Look { program, ahead, negated } => {
                    if self.look(program, *ahead, at) != *negated {
                        stack.push(pc + 1);
                    }
                }
                _ => threads.list.push(pc),
            }
        }
    }

    fn step(&self, program: &[Inst], at: usize, now: &Threads, next: &mut Threads) {
        next.clear();
        let c = self.text[at];
        for pc in &now.list {
            let matches = match &program[*pc] {
                Inst::Char(x) => self.same(*x, c),
                Inst::Set(set) => set.matches(c, self.fold),
                _ => false,
            };
            if matches {
                self.add(program, pc + 1, at + 1, next);
            }
        }
    }

    fn finished(program: &[Inst], threads: &Threads) -> bool {
        threads.list.iter().any(|pc| matches!(program[*pc], Inst::Match))
    }

    /// The end of the longest match that starts at `start`, or of the shortest one.
    fn longest(&self, program: &[Inst], start: usize, shortest: bool) -> Option<usize> {
        let (mut now, mut next) = (Threads::new(program.len()), Threads::new(program.len()));
        self.add(program, 0, start, &mut now);
        let mut end = None;
        for at in start..=self.text.len() {
            if Self::finished(program, &now) {
                end = Some(at);
                if shortest {
                    break;
                }
            }
            if now.list.is_empty() || at == self.text.len() {
                break;
            }
            self.step(program, at, &now, &mut next);
            std::mem::swap(&mut now, &mut next);
        }
        end
    }

    fn reaches(&self, program: &[Inst], start: usize, end: usize) -> bool {
        let (mut now, mut next) = (Threads::new(program.len()), Threads::new(program.len()));
        self.add(program, 0, start, &mut now);
        for at in start..end {
            self.step(program, at, &now, &mut next);
            std::mem::swap(&mut now, &mut next);
        }
        Self::finished(program, &now)
    }

    /// Whether there is a match that starts at `from` or later.
    fn exists(&self, program: &[Inst], from: usize) -> bool {
        let (mut now, mut next) = (Threads::new(program.len()), Threads::new(program.len()));
        for at in from..=self.text.len() {
            self.add(program, 0, at, &mut now);
            if Self::finished(program, &now) {
                return true;
            }
            if at < self.text.len() {
                self.step(program, at, &now, &mut next);
                std::mem::swap(&mut now, &mut next);
            }
        }
        false
    }

    /// Finds the groups of a match by trying one way after the other. `end` is where the match must
    /// end. Without back references a place that failed once always fails, which bounds the time.
    fn groups(&self, regex: &Regex, start: usize, end: Option<usize>) -> Result<Option<Captures>> {
        enum Task {
            Run(usize, usize),
            Restore(usize, usize),
        }
        let program = &regex.program;
        let mut saved = vec![usize::MAX; (regex.groups + 1) * 2];
        let last = end.unwrap_or(self.text.len());
        let mut failed = if regex.back_refs { vec![] } else { vec![false; program.len() * (last - start + 1)] };
        let mut stack = vec![Task::Run(0, start)];
        let mut steps = 0;
        while let Some(task) = stack.pop() {
            let (mut pc, mut at) = match task {
                Task::Restore(slot, value) => {
                    saved[slot] = value;
                    continue;
                }
                Task::Run(pc, at) => (pc, at),
            };
            loop {
                if regex.back_refs {
                    steps += 1;
                    if steps > MAX_STEPS {
                        return Err(DovetailError::sql("54001", "regular expression match is too complex"));
                    }
                } else if std::mem::replace(&mut failed[pc * (last - start + 1) + at - start], true) {
                    break;
                }
                let next = self.text.get(at).copied().filter(|_| at < last);
                let ok = match &program[pc] {
                    Inst::Match if end.is_none_or(|end| end == at) => {
                        saved[0] = start;
                        saved[1] = at;
                        let pairs = saved.chunks(2);
                        return Ok(Some(pairs.map(|p| (p[1] != usize::MAX).then_some((p[0], p[1]))).collect()));
                    }
                    Inst::Match => false,
                    Inst::Char(c) => next.is_some_and(|n| self.same(*c, n)) && { at += 1; true },
                    Inst::Set(set) => next.is_some_and(|n| set.matches(n, self.fold)) && { at += 1; true },
                    Inst::Assert(assert) => self.assert(*assert, at),
                    Inst::Look { program, ahead, negated } => self.look(program, *ahead, at) != *negated,
                    Inst::Save(slot) => {
                        stack.push(Task::Restore(*slot, saved[*slot]));
                        saved[*slot] = at;
                        true
                    }
                    Inst::BackRef(n) => {
                        let (from, to) = (saved[n * 2], saved[n * 2 + 1]);
                        let group = if to == usize::MAX { None } else { self.text.get(from..to) };
                        match group {
                            Some(group) if at + group.len() <= last
                                && group.iter().zip(&self.text[at..]).all(|(a, b)| self.same(*a, *b)) =>
                            {
                                at += group.len();
                                true
                            }
                            _ => false,
                        }
                    }
                    Inst::Jump(to) => {
                        pc = *to;
                        continue;
                    }
                    Inst::Split(a, b) => {
                        stack.push(Task::Run(*b, at));
                        pc = *a;
                        continue;
                    }
                };
                if !ok {
                    break;
                }
                pc += 1;
            }
        }
        Ok(None)
    }
}

impl Regex {
    /// `flags` are the letters that functions such as `regexp_replace` take, without `g`.
    pub fn new(pattern: &str, flags: &str) -> Result<Regex> {
        let mut parser = Parser {
            chars: pattern.chars().collect(),
            at: 0,
            groups: 0,
            depth: 0,
            back_refs: false,
            lines: false,
            dot_lines: true,
            extended: false,
        };
        let mut fold = false;
        let mut literal = false;
        if parser.eat_str("***=") {
            literal = true;
        } else {
            parser.eat_str("***:");
        }
        let mut options: Vec<char> = flags.chars().collect();
        if !literal && parser.chars[parser.at..].starts_with(&['(', '?']) {
            let letters = parser.chars[parser.at + 2..].iter().take_while(|c| c.is_ascii_alphabetic()).count();
            let end = parser.at + 2 + letters;
            if letters > 0 && parser.chars.get(end) == Some(&')') {
                options.extend(&parser.chars[parser.at + 2..end]);
                parser.at = end + 1;
            }
        }
        for option in options {
            match option {
                'i' => fold = true,
                'c' => fold = false,
                'n' | 'm' => (parser.lines, parser.dot_lines) = (true, false),
                'p' => (parser.lines, parser.dot_lines) = (false, false),
                'w' => (parser.lines, parser.dot_lines) = (true, true),
                's' => (parser.lines, parser.dot_lines) = (false, true),
                'x' => parser.extended = true,
                't' => parser.extended = false,
                'q' => literal = true,
                'e' | 'b' => {}
                other => {
                    let message = format!("invalid regular expression option: \"{other}\"");
                    return Err(DovetailError::sql("22023", message));
                }
            }
        }
        let ast = if literal {
            Ast::Concat(parser.chars[parser.at..].iter().map(|c| Ast::Char(*c)).collect())
        } else {
            let ast = parser.alternation()?;
            if parser.at < parser.chars.len() {
                return Err(error("parentheses () not balanced"));
            }
            ast
        };
        let mut program = vec![];
        compile(&ast, &mut program)?;
        program.push(Inst::Match);
        let lazy = is_lazy(&ast).unwrap_or(false);
        Ok(Regex { program, groups: parser.groups, fold, lazy, back_refs: parser.back_refs })
    }

    pub fn is_match(&self, text: &[char]) -> Result<bool> {
        if self.back_refs {
            return Ok(self.find(text, 0)?.is_some());
        }
        Ok(Matcher { text, fold: self.fold }.exists(&self.program, 0))
    }

    /// The first match that starts at `from` or later.
    pub fn find(&self, text: &[char], from: usize) -> Result<Option<Captures>> {
        let matcher = Matcher { text, fold: self.fold };
        if from > text.len() || (!self.back_refs && !matcher.exists(&self.program, from)) {
            return Ok(None);
        }
        for start in from..=text.len() {
            if start % 1024 == 0 {
                check_query_canceled()?;
            }
            let end = match self.back_refs {
                true => None,
                false => match matcher.longest(&self.program, start, self.lazy) {
                    Some(end) => Some(end),
                    None => continue,
                },
            };
            if end.is_some() && self.groups == 0 {
                return Ok(Some(vec![Some((start, end.unwrap()))]));
            }
            if let Some(captures) = matcher.groups(self, start, end)? {
                return Ok(Some(captures));
            }
        }
        Ok(None)
    }

    /// All matches from `from` on that do not overlap.
    pub fn find_all(&self, text: &[char], from: usize) -> Result<Vec<Captures>> {
        let mut found = vec![];
        let mut at = from;
        while let Some(captures) = self.find(text, at)? {
            let (start, end) = captures[0].unwrap();
            at = if end == start { end + 1 } else { end };
            found.push(captures);
        }
        Ok(found)
    }
}

thread_local! {
    static CACHE: RefCell<HashMap<(String, String), Rc<Regex>>> = RefCell::default();
}

/// A compiled expression, which is kept for the next row.
pub fn cached(pattern: &str, flags: &str) -> Result<Rc<Regex>> {
    let key = (pattern.to_owned(), flags.to_owned());
    if let Some(regex) = CACHE.with_borrow(|cache| cache.get(&key).cloned()) {
        return Ok(regex);
    }
    let regex = Rc::new(Regex::new(pattern, flags)?);
    CACHE.with_borrow_mut(|cache| {
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key, regex.clone());
    });
    Ok(regex)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(pattern: &str, flags: &str, text: &str) -> Option<Vec<String>> {
        let text: Vec<char> = text.chars().collect();
        let regex = Regex::new(pattern, flags).unwrap();
        let captures = regex.find(&text, 0).unwrap();
        assert_eq!(regex.is_match(&text).unwrap(), captures.is_some());
        let part = |c: &Option<(usize, usize)>| c.map_or("-".into(), |(a, b)| text[a..b].iter().collect());
        captures.map(|c| c.iter().map(part).collect())
    }

    /// The answers are PostgreSQL's.
    #[test]
    fn finds_what_postgresql_finds() {
        for (pattern, flags, text, expected) in [
            ("a|ab|abcd", "", "xabcd", Some("abcd")),
            ("^(a*)ab$", "", "aab", Some("aab,a")),
            ("^[^@]+@([a-z.]+)\\.com$", "", "user@mail.example.com", Some("user@mail.example.com,mail.example")),
            ("^a{2,3}$", "", "aaaa", None),
            ("a+?", "", "aaa", Some("a")),
            ("(a+?)(b*)", "", "aabb", Some("a,a,")),
            ("\\mcat\\M", "", "a cat b", Some("cat")),
            ("\\mcat\\M", "", "concat", None),
            ("a(?=b)", "", "acab", Some("a")),
            ("a(?!b)", "", "abac", Some("a")),
            ("(?<=x)b", "", "abxb", Some("b")),
            ("(?i)ABC", "", "xabc", Some("abc")),
            ("[[:alpha:]_]+", "", "1ab_c", Some("ab_c")),
            ("[^[:space:]]+", "", "  ab c", Some("ab")),
            ("[\\d-]+", "", "x12-3", Some("12-3")),
            ("(.)\\1", "", "abccd", Some("cc,c")),
            ("^b", "", "a\nb", None),
            ("^b", "n", "a\nb", Some("b")),
            ("a.b", "", "a\nb", Some("a\nb")),
            ("a.b", "n", "a\nb", None),
            ("a b # c", "x", "ab", Some("ab")),
            ("(a)|b", "", "b", Some("b,-")),
            ("***=a.b", "", "a.b", Some("a.b")),
            ("Ş", "i", "ş", Some("ş")),
        ] {
            let expected = expected.map(|e| e.split(',').map(str::to_owned).collect());
            assert_eq!(found(pattern, flags, text), expected, "{pattern}");
        }
        for pattern in ["(", ")", "[a", "*a", "a**", "a{3,2}", "a{256}", "\\q", "[b-a]", "(?z)", "\\1"] {
            assert!(Regex::new(pattern, "").is_err(), "{pattern}");
        }
    }

    #[test]
    fn time_does_not_explode() {
        let text: Vec<char> = "a".repeat(5000).chars().collect();
        for pattern in ["^(a+)+$b", "(a*)*b", "(a|aa)+$b"] {
            assert!(!Regex::new(pattern, "").unwrap().is_match(&text).unwrap());
        }
        assert!(Regex::new("^(a|aa)+$", "").unwrap().find(&text, 0).unwrap().is_some());
        let back = Regex::new("^(a*)*\\1b", "").unwrap().find(&text, 0);
        assert!(back.is_err() || back.unwrap().is_none());
    }
}
