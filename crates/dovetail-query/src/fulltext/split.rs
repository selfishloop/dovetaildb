//! Splits a text into words, numbers, addresses and so on with the states of PostgreSQL's default parser.
//! A state that finds out that it is wrong goes back to where it began, and the next rule is tried there.

use std::ops::Range;

use dovetail_common::stack;

/// After so many `a@a@a@` one after the other, the next one is not looked at.
const MAX_DEPTH: usize = 100;

/// What a piece of a text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A word of letters, or a part of one with hyphens. These have a stem.
    Word,
    /// A word with digits
    NumWord,
    /// The whole of a word with hyphens. Its parts follow.
    HyphenWord,
    HyphenNumWord,
    Number,
    Email,
    Url,
    Host,
    UrlPath,
    File,
    Space,
    Tag,
    Protocol,
    Entity,
}

impl Kind {
    /// Blanks, tags and so on are not searched for.
    pub fn is_searched(self) -> bool {
        !matches!(self, Kind::Space | Kind::Tag | Kind::Protocol | Kind::Entity)
    }
}

#[derive(Debug, PartialEq)]
pub struct Piece {
    pub kind: Kind,
    pub text: String,
}

/// The pieces that are searched for. Words with hyphens and addresses are there as a whole and in parts.
pub fn split(text: &str) -> Vec<Piece> {
    let text: Vec<char> = text.chars().collect();
    let searched = pieces(&text).into_iter().filter(|(kind, _)| kind.is_searched());
    searched.map(|(kind, at)| Piece { kind, text: text[at].iter().collect() }).collect()
}

/// All pieces with their places in the text.
pub fn pieces(text: &[char]) -> Vec<(Kind, Range<usize>)> {
    let mut parser = Parser::new(text, 0, State::Base);
    std::iter::from_fn(|| parser.next()).collect()
}

#[derive(Debug, Clone, Copy)]
enum State {
    Base,
    NumWord,
    AsciiWord,
    Word,
    UInt,
    SignedFirst,
    Signed,
    Space,
    UDecimalFirst,
    UDecimal,
    DecimalFirst,
    Decimal,
    VersionFirst,
    Version,
    MantissaFirst,
    MantissaSign,
    Mantissa,
    EntityFirst,
    Entity,
    EntityNumFirst,
    EntityHexFirst,
    EntityNum,
    EntityHex,
    EntityEnd,
    TagFirst,
    XmlBegin,
    TagCloseFirst,
    TagName,
    TagBeginEnd,
    Tag,
    TagQuote,
    TagDouble,
    TagEscaped,
    TagEnd,
    CommentFirst,
    CommentLast,
    Comment,
    CloseCommentFirst,
    CloseCommentLast,
    CommentEnd,
    HostFirstDomain,
    HostDomainSecond,
    HostDomain,
    PortFirst,
    Port,
    HostFirstAn,
    Host,
    Email,
    ProtocolFirst,
    ProtocolSecond,
    ProtocolEnd,
    Furl,
    UrlPathFirst,
    UrlPathStart,
    UrlPath,
    FileFirst,
    FileTwiddle,
    PathFirst,
    PathFirstFirst,
    PathSecond,
    File,
    FileNext,
    HyphenWordFirst,
    HyphenWord,
    HyphenNumWordFirst,
    HyphenNumWord,
    HyphenDigits,
    HyphenAsciiWordFirst,
    HyphenAsciiWord,
    ParseHyphen,
    HyphenHyphen,
    WordPart,
    AsciiPart,
    NumPart,
    PartDigits,
}

/// Which characters a rule is for.
#[derive(Clone, Copy)]
enum Class {
    End,
    Any,
    Is(char),
    /// `a` to `z`
    Ascii,
    Alpha,
    Digit,
    Hex,
    Alnum,
    NotAlnum,
    /// An accent that is a character of its own
    Mark,
    Blank,
    UrlChar,
    /// Everything between `<script>` and `</script>`
    Skipped,
    /// Only the name of the host is wanted, not the address.
    HostOnly,
    /// The name of a host begins here.
    AHost,
    AUrlPath,
}

#[derive(Clone, Copy)]
enum Action {
    Next,
    /// Remembers this place, to go on with the next rule there if the new state is wrong.
    Push,
    /// Goes back to the remembered place.
    Pop,
    /// Goes on, and the last remembered place is not needed anymore.
    Keep,
    /// Goes back to the remembered state, but not to its place.
    Merge,
    /// Tries the character again in the new state.
    Again,
    Found(Kind),
}

#[derive(Clone, Copy)]
enum Extra {
    /// Looks for the beginning and the end of scripts and styles.
    Tags,
    /// The parts of the word with hyphens are read next.
    Hyphen,
    /// The host and the path of the address are read next.
    Url,
}

struct Rule {
    class: Class,
    action: Action,
    /// `None`: it stays the same.
    next: Option<State>,
    extra: Option<Extra>,
}

const fn r(class: Class, action: Action, next: Option<State>) -> Rule {
    Rule { class, action, next, extra: None }
}

impl Rule {
    const fn with(self, extra: Extra) -> Rule {
        Rule { extra: Some(extra), ..self }
    }
}

#[derive(Clone, Copy)]
struct Position {
    at: usize,
    state: State,
    /// The first rule to try
    rule: usize,
}

struct Parser<'a> {
    text: &'a [char],
    start: usize,
    now: Position,
    before: Vec<Position>,
    skips: bool,
    host_only: bool,
    depth: usize,
}

fn is_alpha(c: char) -> bool {
    // The digits of other languages count as letters.
    c.is_alphabetic() || matches!(c, '\u{660}'..='\u{669}' | '\u{6f0}'..='\u{6f9}' | '\u{966}'..='\u{96f}' | '\u{ff10}'..='\u{ff19}')
}

fn is_alnum(c: char) -> bool {
    is_alpha(c) || c.is_ascii_digit()
}

fn is_mark(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{483}'..='\u{489}' | '\u{591}'..='\u{5bd}' | '\u{64b}'..='\u{65f}' | '\u{93c}' | '\u{94d}'
        | '\u{200b}'..='\u{200f}' | '\u{20d0}'..='\u{20f0}' | '\u{fe00}'..='\u{fe0f}' | '\u{fe20}'..='\u{fe2f}')
}

impl<'a> Parser<'a> {
    fn new(text: &'a [char], at: usize, state: State) -> Parser<'a> {
        Parser { text, start: at, now: Position { at, state, rule: 0 }, before: vec![], skips: false, host_only: false, depth: 0 }
    }

    fn next(&mut self) -> Option<(Kind, Range<usize>)> {
        self.start = self.now.at;
        loop {
            let c = self.text.get(self.now.at).copied();
            let rules = rules(self.now.state);
            let mut i = self.now.rule;
            // The end of an address that `is_in` finds becomes the place.
            while !self.is_in(rules[i].class, c) {
                i += 1;
            }
            let rule = &rules[i];
            self.now.rule = 0;
            let end = self.now.at;
            match rule.extra {
                Some(Extra::Tags) => self.look_at_tag(),
                Some(Extra::Hyphen) => self.now.at = self.start,
                Some(Extra::Url) => {
                    self.now.at = self.start;
                    self.host_only = true;
                }
                None => {}
            }
            match rule.action {
                Action::Next | Action::Again => {}
                Action::Push => self.before.push(Position { rule: i + 1, ..self.now }),
                Action::Pop => self.now = self.before.pop()?,
                Action::Keep => drop(self.before.pop()),
                Action::Merge => self.now = Position { at: self.now.at, rule: 0, ..self.before.pop()? },
                Action::Found(_) => self.before.clear(),
            }
            if let Some(state) = rule.next {
                self.now.state = state;
            }
            match rule.action {
                Action::Found(kind) => return Some((kind, self.start..end)),
                Action::Pop | Action::Again => {}
                _ if self.now.at >= self.text.len() => return None,
                _ => self.now.at += 1,
            }
        }
    }

    fn is_in(&mut self, class: Class, c: Option<char>) -> bool {
        let is = |f: fn(char) -> bool| c.is_some_and(f);
        match class {
            Class::End => c.is_none(),
            Class::Any => true,
            Class::Is(one) => c == Some(one),
            Class::Ascii => is(|c| c.is_ascii_alphabetic()),
            Class::Alpha => is(is_alpha),
            Class::Digit => is(|c| c.is_ascii_digit()),
            Class::Hex => is(|c| c.is_ascii_hexdigit()),
            Class::Alnum => is(is_alnum),
            Class::NotAlnum => is(|c| !is_alnum(c)),
            Class::Mark => is(is_mark),
            Class::Blank => is(char::is_whitespace),
            Class::UrlChar => is(|c| matches!(c, '!'..='~') && !matches!(c, '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}')),
            Class::Skipped => c.is_some() && self.skips,
            Class::HostOnly => std::mem::take(&mut self.host_only),
            Class::AHost => {
                if self.depth == MAX_DEPTH {
                    return false;
                }
                let mut parser = Parser { host_only: true, depth: self.depth + 1, ..Parser::new(self.text, self.now.at, State::Base) };
                let found = if stack::is_low() { stack::grow(|| parser.next()) } else { parser.next() };
                self.reads(found, Kind::Host)
            }
            Class::AUrlPath => {
                let found = Parser::new(self.text, self.now.at, State::UrlPathFirst).next();
                self.reads(found, Kind::UrlPath)
            }
        }
    }

    fn reads(&mut self, found: Option<(Kind, Range<usize>)>, wanted: Kind) -> bool {
        match found {
            Some((kind, at)) if kind == wanted => {
                self.now.at = at.end;
                true
            }
            _ => false,
        }
    }

    fn look_at_tag(&mut self) {
        let tag: String = self.text[self.start..self.now.at].iter().take(9).collect::<String>().to_ascii_lowercase();
        match tag.trim_end() {
            "<script" | "<style" => self.skips = true,
            "</script" | "</style" => self.skips = false,
            _ => {}
        }
    }
}

fn rules(state: State) -> &'static [Rule] {
    use Action::*;
    use Class::*;
    match state {
        State::Base => {
            const { &[
                r(End, Next, None),
                r(Is('<'), Push, Some(State::TagFirst)),
                r(Skipped, Next, Some(State::Space)),
                r(Ascii, Next, Some(State::AsciiWord)),
                r(Alpha, Next, Some(State::Word)),
                r(Digit, Next, Some(State::UInt)),
                r(Is('-'), Push, Some(State::SignedFirst)),
                r(Is('+'), Push, Some(State::SignedFirst)),
                r(Is('&'), Push, Some(State::EntityFirst)),
                r(Is('~'), Push, Some(State::FileTwiddle)),
                r(Is('/'), Push, Some(State::FileFirst)),
                r(Is('.'), Push, Some(State::PathFirstFirst)),
                r(Any, Next, Some(State::Space)),
            ] }
        }
        State::NumWord => {
            const { &[
                r(End, Found(Kind::NumWord), Some(State::Base)),
                r(Alnum, Next, None),
                r(Mark, Next, None),
                r(Is('@'), Push, Some(State::Email)),
                r(Is('/'), Push, Some(State::FileFirst)),
                r(Is('.'), Push, Some(State::FileNext)),
                r(Is('-'), Push, Some(State::HyphenNumWordFirst)),
                r(Any, Found(Kind::NumWord), Some(State::Base)),
            ] }
        }
        State::AsciiWord => {
            const { &[
                r(End, Found(Kind::Word), Some(State::Base)),
                r(Ascii, Next, None),
                r(Is('.'), Push, Some(State::HostFirstDomain)),
                r(Is('.'), Push, Some(State::FileNext)),
                r(Is('-'), Push, Some(State::HostFirstAn)),
                r(Is('-'), Push, Some(State::HyphenAsciiWordFirst)),
                r(Is('_'), Push, Some(State::HostFirstAn)),
                r(Is('@'), Push, Some(State::Email)),
                r(Is(':'), Push, Some(State::ProtocolFirst)),
                r(Is('/'), Push, Some(State::FileFirst)),
                r(Digit, Push, Some(State::Host)),
                r(Digit, Next, Some(State::NumWord)),
                r(Alpha, Next, Some(State::Word)),
                r(Mark, Next, Some(State::Word)),
                r(Any, Found(Kind::Word), Some(State::Base)),
            ] }
        }
        State::Word => {
            const { &[
                r(End, Found(Kind::Word), Some(State::Base)),
                r(Alpha, Next, None),
                r(Mark, Next, None),
                r(Digit, Next, Some(State::NumWord)),
                r(Is('-'), Push, Some(State::HyphenWordFirst)),
                r(Any, Found(Kind::Word), Some(State::Base)),
            ] }
        }
        State::UInt => {
            const { &[
                r(End, Found(Kind::Number), Some(State::Base)),
                r(Digit, Next, None),
                r(Is('.'), Push, Some(State::HostFirstDomain)),
                r(Is('.'), Push, Some(State::UDecimalFirst)),
                r(Is('e'), Push, Some(State::MantissaFirst)),
                r(Is('E'), Push, Some(State::MantissaFirst)),
                r(Is('-'), Push, Some(State::HostFirstAn)),
                r(Is('_'), Push, Some(State::HostFirstAn)),
                r(Is('@'), Push, Some(State::Email)),
                r(Ascii, Push, Some(State::Host)),
                r(Alpha, Next, Some(State::NumWord)),
                r(Mark, Next, Some(State::NumWord)),
                r(Is('/'), Push, Some(State::FileFirst)),
                r(Any, Found(Kind::Number), Some(State::Base)),
            ] }
        }
        State::SignedFirst => {
            const { &[
                r(End, Pop, None),
                r(Digit, Keep, Some(State::Signed)),
                r(Any, Pop, None),
            ] }
        }
        State::Signed => {
            const { &[
                r(End, Found(Kind::Number), Some(State::Base)),
                r(Digit, Next, None),
                r(Is('.'), Push, Some(State::DecimalFirst)),
                r(Is('e'), Push, Some(State::MantissaFirst)),
                r(Is('E'), Push, Some(State::MantissaFirst)),
                r(Any, Found(Kind::Number), Some(State::Base)),
            ] }
        }
        State::Space => {
            const { &[
                r(End, Found(Kind::Space), Some(State::Base)),
                r(Is('<'), Found(Kind::Space), Some(State::Base)),
                r(Skipped, Next, None),
                r(Is('-'), Found(Kind::Space), Some(State::Base)),
                r(Is('+'), Found(Kind::Space), Some(State::Base)),
                r(Is('&'), Found(Kind::Space), Some(State::Base)),
                r(Is('/'), Found(Kind::Space), Some(State::Base)),
                r(NotAlnum, Next, None),
                r(Any, Found(Kind::Space), Some(State::Base)),
            ] }
        }
        State::UDecimalFirst => {
            const { &[
                r(End, Pop, None),
                r(Digit, Keep, Some(State::UDecimal)),
                r(Any, Pop, None),
            ] }
        }
        State::UDecimal => {
            const { &[
                r(End, Found(Kind::Number), Some(State::Base)),
                r(Digit, Next, None),
                r(Is('.'), Push, Some(State::VersionFirst)),
                r(Is('e'), Push, Some(State::MantissaFirst)),
                r(Is('E'), Push, Some(State::MantissaFirst)),
                r(Any, Found(Kind::Number), Some(State::Base)),
            ] }
        }
        State::DecimalFirst => {
            const { &[
                r(End, Pop, None),
                r(Digit, Keep, Some(State::Decimal)),
                r(Any, Pop, None),
            ] }
        }
        State::Decimal => {
            const { &[
                r(End, Found(Kind::Number), Some(State::Base)),
                r(Digit, Next, None),
                r(Is('e'), Push, Some(State::MantissaFirst)),
                r(Is('E'), Push, Some(State::MantissaFirst)),
                r(Any, Found(Kind::Number), Some(State::Base)),
            ] }
        }
        State::VersionFirst => {
            const { &[
                r(End, Pop, None),
                r(Digit, Keep, Some(State::Version)),
                r(Any, Pop, None),
            ] }
        }
        State::Version => {
            const { &[
                r(End, Found(Kind::Number), Some(State::Base)),
                r(Digit, Next, None),
                r(Is('.'), Push, Some(State::VersionFirst)),
                r(Any, Found(Kind::Number), Some(State::Base)),
            ] }
        }
        State::MantissaFirst => {
            const { &[
                r(End, Pop, None),
                r(Digit, Keep, Some(State::Mantissa)),
                r(Is('+'), Next, Some(State::MantissaSign)),
                r(Is('-'), Next, Some(State::MantissaSign)),
                r(Any, Pop, None),
            ] }
        }
        State::MantissaSign => {
            const { &[
                r(End, Pop, None),
                r(Digit, Keep, Some(State::Mantissa)),
                r(Any, Pop, None),
            ] }
        }
        State::Mantissa => {
            const { &[
                r(End, Found(Kind::Number), Some(State::Base)),
                r(Digit, Next, None),
                r(Any, Found(Kind::Number), Some(State::Base)),
            ] }
        }
        State::EntityFirst => {
            const { &[
                r(End, Pop, None),
                r(Is('#'), Next, Some(State::EntityNumFirst)),
                r(Ascii, Next, Some(State::Entity)),
                r(Is(':'), Next, Some(State::Entity)),
                r(Is('_'), Next, Some(State::Entity)),
                r(Any, Pop, None),
            ] }
        }
        State::Entity => {
            const { &[
                r(End, Pop, None),
                r(Alnum, Next, None),
                r(Is(':'), Next, None),
                r(Is('_'), Next, None),
                r(Is('.'), Next, None),
                r(Is('-'), Next, None),
                r(Is(';'), Next, Some(State::EntityEnd)),
                r(Any, Pop, None),
            ] }
        }
        State::EntityNumFirst => {
            const { &[
                r(End, Pop, None),
                r(Is('x'), Next, Some(State::EntityHexFirst)),
                r(Is('X'), Next, Some(State::EntityHexFirst)),
                r(Digit, Next, Some(State::EntityNum)),
                r(Any, Pop, None),
            ] }
        }
        State::EntityHexFirst => {
            const { &[
                r(End, Pop, None),
                r(Hex, Next, Some(State::EntityHex)),
                r(Any, Pop, None),
            ] }
        }
        State::EntityNum => {
            const { &[
                r(End, Pop, None),
                r(Digit, Next, None),
                r(Is(';'), Next, Some(State::EntityEnd)),
                r(Any, Pop, None),
            ] }
        }
        State::EntityHex => {
            const { &[
                r(End, Pop, None),
                r(Hex, Next, None),
                r(Is(';'), Next, Some(State::EntityEnd)),
                r(Any, Pop, None),
            ] }
        }
        State::EntityEnd => {
            const { &[
                r(Any, Found(Kind::Entity), Some(State::Base)),
            ] }
        }
        State::TagFirst => {
            const { &[
                r(End, Pop, None),
                r(Is('/'), Push, Some(State::TagCloseFirst)),
                r(Is('!'), Push, Some(State::CommentFirst)),
                r(Is('?'), Push, Some(State::XmlBegin)),
                r(Ascii, Push, Some(State::TagName)),
                r(Is(':'), Push, Some(State::TagName)),
                r(Is('_'), Push, Some(State::TagName)),
                r(Any, Pop, None),
            ] }
        }
        State::XmlBegin => {
            const { &[
                r(End, Pop, None),
                r(Is('x'), Next, Some(State::Tag)),
                r(Any, Pop, None),
            ] }
        }
        State::TagCloseFirst => {
            const { &[
                r(End, Pop, None),
                r(Ascii, Next, Some(State::TagName)),
                r(Any, Pop, None),
            ] }
        }
        State::TagName => {
            const { &[
                r(End, Pop, None),
                r(Is('/'), Next, Some(State::TagBeginEnd)),
                r(Is('>'), Next, Some(State::TagEnd)).with(Extra::Tags),
                r(Blank, Next, Some(State::Tag)).with(Extra::Tags),
                r(Alnum, Next, None),
                r(Is(':'), Next, None),
                r(Is('_'), Next, None),
                r(Is('.'), Next, None),
                r(Is('-'), Next, None),
                r(Any, Pop, None),
            ] }
        }
        State::TagBeginEnd => {
            const { &[
                r(End, Pop, None),
                r(Is('>'), Next, Some(State::TagEnd)),
                r(Any, Pop, None),
            ] }
        }
        State::Tag => {
            const { &[
                r(End, Pop, None),
                r(Is('>'), Next, Some(State::TagEnd)).with(Extra::Tags),
                r(Is('\''), Next, Some(State::TagQuote)),
                r(Is('"'), Next, Some(State::TagDouble)),
                r(Ascii, Next, None),
                r(Digit, Next, None),
                r(Is('='), Next, None),
                r(Is('-'), Next, None),
                r(Is('_'), Next, None),
                r(Is('#'), Next, None),
                r(Is('/'), Next, None),
                r(Is(':'), Next, None),
                r(Is('.'), Next, None),
                r(Is('&'), Next, None),
                r(Is('?'), Next, None),
                r(Is('%'), Next, None),
                r(Is('~'), Next, None),
                r(Blank, Next, None).with(Extra::Tags),
                r(Any, Pop, None),
            ] }
        }
        State::TagQuote => {
            const { &[
                r(End, Pop, None),
                r(Is('\\'), Push, Some(State::TagEscaped)),
                r(Is('\''), Next, Some(State::Tag)),
                r(Any, Next, None),
            ] }
        }
        State::TagDouble => {
            const { &[
                r(End, Pop, None),
                r(Is('\\'), Push, Some(State::TagEscaped)),
                r(Is('"'), Next, Some(State::Tag)),
                r(Any, Next, None),
            ] }
        }
        State::TagEscaped => {
            const { &[
                r(End, Pop, None),
                r(Any, Merge, None),
            ] }
        }
        State::TagEnd => {
            const { &[
                r(Any, Found(Kind::Tag), Some(State::Base)),
            ] }
        }
        State::CommentFirst => {
            const { &[
                r(End, Pop, None),
                r(Is('-'), Next, Some(State::CommentLast)),
                r(Is('D'), Next, Some(State::Tag)),
                r(Is('d'), Next, Some(State::Tag)),
                r(Any, Pop, None),
            ] }
        }
        State::CommentLast => {
            const { &[
                r(End, Pop, None),
                r(Is('-'), Next, Some(State::Comment)),
                r(Any, Pop, None),
            ] }
        }
        State::Comment => {
            const { &[
                r(End, Pop, None),
                r(Is('-'), Next, Some(State::CloseCommentFirst)),
                r(Any, Next, None),
            ] }
        }
        State::CloseCommentFirst => {
            const { &[
                r(End, Pop, None),
                r(Is('-'), Next, Some(State::CloseCommentLast)),
                r(Any, Next, Some(State::Comment)),
            ] }
        }
        State::CloseCommentLast => {
            const { &[
                r(End, Pop, None),
                r(Is('-'), Next, None),
                r(Is('>'), Next, Some(State::CommentEnd)),
                r(Any, Next, Some(State::Comment)),
            ] }
        }
        State::CommentEnd => {
            const { &[
                r(Any, Found(Kind::Tag), Some(State::Base)),
            ] }
        }
        State::HostFirstDomain => {
            const { &[
                r(End, Pop, None),
                r(Ascii, Next, Some(State::HostDomainSecond)),
                r(Digit, Next, Some(State::Host)),
                r(Any, Pop, None),
            ] }
        }
        State::HostDomainSecond => {
            const { &[
                r(End, Pop, None),
                r(Ascii, Next, Some(State::HostDomain)),
                r(Digit, Push, Some(State::Host)),
                r(Is('-'), Push, Some(State::HostFirstAn)),
                r(Is('_'), Push, Some(State::HostFirstAn)),
                r(Is('.'), Push, Some(State::HostFirstDomain)),
                r(Is('@'), Push, Some(State::Email)),
                r(Any, Pop, None),
            ] }
        }
        State::HostDomain => {
            const { &[
                r(End, Found(Kind::Host), Some(State::Base)),
                r(Ascii, Next, None),
                r(Digit, Push, Some(State::Host)),
                r(Is(':'), Push, Some(State::PortFirst)),
                r(Is('-'), Push, Some(State::HostFirstAn)),
                r(Is('_'), Push, Some(State::HostFirstAn)),
                r(Is('.'), Push, Some(State::HostFirstDomain)),
                r(Is('@'), Push, Some(State::Email)),
                r(Digit, Pop, None),
                r(HostOnly, Found(Kind::Host), Some(State::UrlPathStart)),
                r(Is('/'), Push, Some(State::Furl)),
                r(Any, Found(Kind::Host), Some(State::Base)),
            ] }
        }
        State::PortFirst => {
            const { &[
                r(End, Pop, None),
                r(Digit, Next, Some(State::Port)),
                r(Any, Pop, None),
            ] }
        }
        State::Port => {
            const { &[
                r(End, Found(Kind::Host), Some(State::Base)),
                r(Digit, Next, None),
                r(HostOnly, Found(Kind::Host), Some(State::UrlPathStart)),
                r(Is('/'), Push, Some(State::Furl)),
                r(Any, Found(Kind::Host), Some(State::Base)),
            ] }
        }
        State::HostFirstAn => {
            const { &[
                r(End, Pop, None),
                r(Digit, Next, Some(State::Host)),
                r(Ascii, Next, Some(State::Host)),
                r(Any, Pop, None),
            ] }
        }
        State::Host => {
            const { &[
                r(End, Pop, None),
                r(Digit, Next, None),
                r(Ascii, Next, None),
                r(Is('@'), Push, Some(State::Email)),
                r(Is('.'), Push, Some(State::HostFirstDomain)),
                r(Is('-'), Push, Some(State::HostFirstAn)),
                r(Is('_'), Push, Some(State::HostFirstAn)),
                r(Any, Pop, None),
            ] }
        }
        State::Email => {
            const { &[
                r(End, Pop, None),
                r(AHost, Found(Kind::Email), Some(State::Base)),
                r(Any, Pop, None),
            ] }
        }
        State::ProtocolFirst => {
            const { &[
                r(End, Pop, None),
                r(Is('/'), Next, Some(State::ProtocolSecond)),
                r(Any, Pop, None),
            ] }
        }
        State::ProtocolSecond => {
            const { &[
                r(End, Pop, None),
                r(Is('/'), Next, Some(State::ProtocolEnd)),
                r(Any, Pop, None),
            ] }
        }
        State::ProtocolEnd => {
            const { &[
                r(Any, Found(Kind::Protocol), Some(State::Base)),
            ] }
        }
        State::Furl => {
            const { &[
                r(End, Pop, None),
                r(AUrlPath, Found(Kind::Url), Some(State::Base)).with(Extra::Url),
                r(Any, Pop, None),
            ] }
        }
        State::UrlPathFirst => {
            const { &[
                r(End, Pop, None),
                r(UrlChar, Next, Some(State::UrlPath)),
                r(Any, Pop, None),
            ] }
        }
        State::UrlPathStart => {
            const { &[
                r(Any, Next, Some(State::UrlPath)),
            ] }
        }
        State::UrlPath => {
            const { &[
                r(End, Found(Kind::UrlPath), Some(State::Base)),
                r(UrlChar, Next, None),
                r(Any, Found(Kind::UrlPath), Some(State::Base)),
            ] }
        }
        State::FileFirst => {
            const { &[
                r(End, Pop, None),
                r(Ascii, Next, Some(State::File)),
                r(Digit, Next, Some(State::File)),
                r(Is('.'), Next, Some(State::PathFirst)),
                r(Is('_'), Next, Some(State::File)),
                r(Is('~'), Push, Some(State::FileTwiddle)),
                r(Any, Pop, None),
            ] }
        }
        State::FileTwiddle => {
            const { &[
                r(End, Pop, None),
                r(Ascii, Next, Some(State::File)),
                r(Digit, Next, Some(State::File)),
                r(Is('_'), Next, Some(State::File)),
                r(Is('/'), Next, Some(State::FileFirst)),
                r(Any, Pop, None),
            ] }
        }
        State::PathFirst => {
            const { &[
                r(End, Pop, None),
                r(Ascii, Next, Some(State::File)),
                r(Digit, Next, Some(State::File)),
                r(Is('_'), Next, Some(State::File)),
                r(Is('.'), Next, Some(State::PathSecond)),
                r(Is('/'), Next, Some(State::FileFirst)),
                r(Any, Pop, None),
            ] }
        }
        State::PathFirstFirst => {
            const { &[
                r(End, Pop, None),
                r(Is('.'), Next, Some(State::PathSecond)),
                r(Is('/'), Next, Some(State::FileFirst)),
                r(Any, Pop, None),
            ] }
        }
        State::PathSecond => {
            const { &[
                r(End, Found(Kind::File), Some(State::Base)),
                r(Is('/'), Push, Some(State::FileFirst)),
                r(Is('/'), Found(Kind::File), Some(State::Base)),
                r(Blank, Found(Kind::File), Some(State::Base)),
                r(Any, Pop, None),
            ] }
        }
        State::File => {
            const { &[
                r(End, Found(Kind::File), Some(State::Base)),
                r(Ascii, Next, None),
                r(Digit, Next, None),
                r(Is('.'), Push, Some(State::FileNext)),
                r(Is('_'), Next, None),
                r(Is('-'), Next, None),
                r(Is('/'), Push, Some(State::FileFirst)),
                r(Any, Found(Kind::File), Some(State::Base)),
            ] }
        }
        State::FileNext => {
            const { &[
                r(End, Pop, None),
                r(Ascii, Keep, Some(State::File)),
                r(Digit, Keep, Some(State::File)),
                r(Is('_'), Keep, Some(State::File)),
                r(Any, Pop, None),
            ] }
        }
        State::HyphenWordFirst => {
            const { &[
                r(End, Pop, None),
                r(Alpha, Next, Some(State::HyphenWord)),
                r(Digit, Next, Some(State::HyphenDigits)),
                r(Any, Pop, None),
            ] }
        }
        State::HyphenWord => {
            const { &[
                r(End, Found(Kind::HyphenWord), Some(State::ParseHyphen)).with(Extra::Hyphen),
                r(Alpha, Next, None),
                r(Mark, Next, None),
                r(Digit, Next, Some(State::HyphenNumWord)),
                r(Is('-'), Push, Some(State::HyphenWordFirst)),
                r(Any, Found(Kind::HyphenWord), Some(State::ParseHyphen)).with(Extra::Hyphen),
            ] }
        }
        State::HyphenNumWordFirst => {
            const { &[
                r(End, Pop, None),
                r(Alpha, Next, Some(State::HyphenNumWord)),
                r(Digit, Next, Some(State::HyphenDigits)),
                r(Any, Pop, None),
            ] }
        }
        State::HyphenNumWord => {
            const { &[
                r(End, Found(Kind::HyphenNumWord), Some(State::ParseHyphen)).with(Extra::Hyphen),
                r(Alnum, Next, None),
                r(Mark, Next, None),
                r(Is('-'), Push, Some(State::HyphenNumWordFirst)),
                r(Any, Found(Kind::HyphenNumWord), Some(State::ParseHyphen)).with(Extra::Hyphen),
            ] }
        }
        State::HyphenDigits => {
            const { &[
                r(End, Pop, None),
                r(Digit, Next, None),
                r(Alpha, Next, Some(State::HyphenNumWord)),
                r(Mark, Next, Some(State::HyphenNumWord)),
                r(Any, Pop, None),
            ] }
        }
        State::HyphenAsciiWordFirst => {
            const { &[
                r(End, Pop, None),
                r(Ascii, Next, Some(State::HyphenAsciiWord)),
                r(Alpha, Next, Some(State::HyphenWord)),
                r(Digit, Next, Some(State::HyphenDigits)),
                r(Any, Pop, None),
            ] }
        }
        State::HyphenAsciiWord => {
            const { &[
                r(End, Found(Kind::HyphenWord), Some(State::ParseHyphen)).with(Extra::Hyphen),
                r(Ascii, Next, None),
                r(Alpha, Next, Some(State::HyphenWord)),
                r(Mark, Next, Some(State::HyphenWord)),
                r(Digit, Next, Some(State::HyphenNumWord)),
                r(Is('-'), Push, Some(State::HyphenAsciiWordFirst)),
                r(Any, Found(Kind::HyphenWord), Some(State::ParseHyphen)).with(Extra::Hyphen),
            ] }
        }
        State::ParseHyphen => {
            const { &[
                r(End, Again, Some(State::Base)),
                r(Ascii, Next, Some(State::AsciiPart)),
                r(Alpha, Next, Some(State::WordPart)),
                r(Digit, Push, Some(State::PartDigits)),
                r(Is('-'), Push, Some(State::HyphenHyphen)),
                r(Any, Again, Some(State::Base)),
            ] }
        }
        State::HyphenHyphen => {
            const { &[
                r(End, Pop, None),
                r(Alnum, Found(Kind::Space), Some(State::ParseHyphen)),
                r(Mark, Found(Kind::Space), Some(State::ParseHyphen)),
                r(Any, Pop, None),
            ] }
        }
        State::WordPart => {
            const { &[
                r(End, Found(Kind::Word), Some(State::Base)),
                r(Alpha, Next, None),
                r(Mark, Next, None),
                r(Digit, Next, Some(State::NumPart)),
                r(Any, Found(Kind::Word), Some(State::ParseHyphen)),
            ] }
        }
        State::AsciiPart => {
            const { &[
                r(End, Found(Kind::Word), Some(State::Base)),
                r(Ascii, Next, None),
                r(Alpha, Next, Some(State::WordPart)),
                r(Mark, Next, Some(State::WordPart)),
                r(Digit, Next, Some(State::NumPart)),
                r(Any, Found(Kind::Word), Some(State::ParseHyphen)),
            ] }
        }
        State::NumPart => {
            const { &[
                r(End, Found(Kind::NumWord), Some(State::Base)),
                r(Alnum, Next, None),
                r(Mark, Next, None),
                r(Any, Found(Kind::NumWord), Some(State::ParseHyphen)),
            ] }
        }
        State::PartDigits => {
            const { &[
                r(End, Pop, None),
                r(Digit, Next, None),
                r(Alpha, Keep, Some(State::NumPart)),
                r(Mark, Keep, Some(State::NumPart)),
                r(Any, Pop, None),
            ] }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str) -> String {
        split(text).into_iter().map(|p| p.text).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn pieces_are_those_of_postgresql() {
        for (text, want) in [
            ("DN-100/PN16", "DN -100 /PN16"),
            ("x-ray up-to-date", "x-ray x ray up-to-date up to date"),
            ("mail a.b@c-d.com/x", "mail a.b@c-d.com /x"),
            ("http://www.a.com:80/b?c=1 ok", "www.a.com:80/b?c=1 www.a.com:80 /b?c=1 ok"),
            ("3x2,5 10.5 1.2.3 -4 1e5 m²", "3x2 5 10.5 1.2.3 -4 1e5 m"),
            ("a <b>c</b> &amp; <!-- d --> <script>e</script> f/", "a c f"),
            ("~/a.txt ../b", "~/a.txt /b"),
        ] {
            assert_eq!(all(text), want, "{text}");
        }
    }

    /// Going back must not take longer and longer.
    #[test]
    fn long_texts_are_no_problem() {
        for part in ["a-", "a.", "a_1", "1.", "a/", "<a ", "&a", "a@", "a.b@", "-1", "http://a.bc/"] {
            split(&part.repeat(2000));
        }
        split(&"a.b@".repeat(50_000));
    }
}
