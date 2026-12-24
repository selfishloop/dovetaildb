//! Splits a text into words, numbers, addresses and so on, like PostgreSQL's default parser.

/// What a piece of a text is. Everything else, such as blanks and tags, is not searched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A word of letters, or a part of one with hyphens. These have a stem.
    Word,
    /// A number, an address, a name of a file, or a word with digits
    Other,
}

#[derive(Debug, PartialEq)]
pub struct Piece {
    pub kind: Kind,
    pub text: String,
}

fn alpha(c: char) -> bool {
    c.is_alphabetic()
}

fn alnum(c: char) -> bool {
    c.is_alphanumeric()
}

struct Splitter {
    text: Vec<char>,
    out: Vec<Piece>,
}

pub fn split(text: &str) -> Vec<Piece> {
    let mut s = Splitter { text: text.chars().collect(), out: vec![] };
    let mut at = 0;
    while at < s.text.len() {
        at = s.piece(at).max(at + 1);
    }
    s.out
}

impl Splitter {
    fn at(&self, i: usize) -> char {
        self.text.get(i).copied().unwrap_or('\0')
    }

    /// The end of the characters from `from` on for which `f` is true.
    fn run(&self, from: usize, f: impl Fn(char) -> bool) -> usize {
        let mut end = from;
        while end < self.text.len() && f(self.text[end]) {
            end += 1;
        }
        end
    }

    fn add(&mut self, kind: Kind, from: usize, to: usize) {
        self.out.push(Piece { kind, text: self.text[from..to].iter().collect() });
    }

    /// Reads one piece and returns its end. It is `at` if there is none.
    fn piece(&mut self, at: usize) -> usize {
        let c = self.at(at);
        if c == '<' {
            return self.tag(at).unwrap_or(at);
        }
        if c == '&' {
            return self.entity(at).unwrap_or(at);
        }
        let ends = [self.word(at).map(|w| w.end), self.number(at), self.host(at).map(|h| h.1), self.file(at)];
        if let Some(end) = self.protocol(at) {
            return end;
        }
        if let Some(end) = self.email(at) {
            self.add(Kind::Other, at, end);
            return end;
        }
        let longest = ends.iter().flatten().copied().max().unwrap_or(at);
        if let Some((name, host)) = self.host(at) {
            if host >= longest || self.at(host) == '/' {
                if let Some(path) = self.path(host) {
                    self.add(Kind::Other, at, path);
                    self.add(Kind::Other, at, host);
                    self.add(Kind::Other, host, path);
                    return path;
                }
                if host >= longest {
                    self.add(Kind::Other, at, host);
                    return host;
                }
            }
            let _ = name;
        }
        if longest == at {
            return at;
        }
        if self.number(at) == Some(longest) || self.file(at) == Some(longest) {
            self.add(Kind::Other, at, longest);
            return longest;
        }
        let Some(word) = self.word(at) else { return at };
        self.add(word.kind, at, word.end);
        if word.parts.len() > 1 {
            for (from, to) in word.parts {
                let is_word = self.text[from..to].iter().all(|c| alpha(*c));
                self.add(if is_word { Kind::Word } else { Kind::Other }, from, to);
            }
        }
        word.end
    }

    /// `word`, `word2` or `word-word`
    fn word(&self, at: usize) -> Option<Word> {
        let end = self.run(at, alnum);
        if end == at || !self.text[at..end].iter().any(|c| alpha(*c)) {
            return None;
        }
        let mut word = Word { kind: Kind::Word, end, parts: vec![(at, end)] };
        while self.at(word.end) == '-' && alpha(self.at(word.end + 1)) {
            let from = word.end + 1;
            word.end = self.run(from, alnum);
            word.parts.push((from, word.end));
        }
        if self.text[at..word.end].iter().any(|c| c.is_numeric()) {
            word.kind = Kind::Other;
        }
        Some(word)
    }

    /// `-12`, `3.14`, `1.2.3` or `1e5`
    fn number(&self, at: usize) -> Option<usize> {
        let digit = |c: char| c.is_ascii_digit();
        let start = if matches!(self.at(at), '+' | '-') { at + 1 } else { at };
        let mut end = self.run(start, digit);
        if end == start {
            return None;
        }
        let mut dots = 0;
        while self.at(end) == '.' && digit(self.at(end + 1)) {
            let next = self.run(end + 1, digit);
            dots += 1;
            if dots > 1 && start != at {
                break;
            }
            end = next;
        }
        if dots <= 1 && matches!(self.at(end), 'e' | 'E') {
            let sign = matches!(self.at(end + 1), '+' | '-') as usize;
            let exponent = self.run(end + 1 + sign, digit);
            if exponent > end + 1 + sign {
                end = exponent;
            }
        }
        Some(end)
    }

    /// The end of the name and of the port after it.
    fn host(&self, at: usize) -> Option<(usize, usize)> {
        let part = |from: usize| -> usize {
            if !self.at(from).is_ascii_alphanumeric() {
                return from;
            }
            let mut end = self.run(from, |c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            while matches!(self.at(end - 1), '-' | '_') {
                end -= 1;
            }
            end
        };
        let mut end = part(at);
        let mut best = None;
        while end > at && self.at(end) == '.' {
            let next = part(end + 1);
            if next == end + 1 {
                break;
            }
            let is_domain = next - end > 2 && self.text[end + 1..next].iter().all(|c| c.is_ascii_alphabetic());
            if is_domain {
                best = Some(next);
            }
            end = next;
        }
        let name = best?;
        let port = if self.at(name) == ':' { self.run(name + 1, |c| c.is_ascii_digit()) } else { name };
        Some((name, if port > name + 1 { port } else { name }))
    }

    fn path(&self, at: usize) -> Option<usize> {
        if self.at(at) != '/' {
            return None;
        }
        let end = self.run(at, |c| !c.is_whitespace() && !matches!(c, '<' | '>' | '"' | '\'' | '`' | '\0'));
        Some(end).filter(|e| *e > at + 1)
    }

    fn file(&self, at: usize) -> Option<usize> {
        let name = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        let mut end = at;
        let mut is_file = false;
        if self.at(at) == '/' {
            is_file = true;
        } else if !self.at(at).is_ascii_alphabetic() {
            return None;
        }
        loop {
            if self.at(end) == '/' {
                end += 1;
                is_file = true;
            }
            let next = self.run(end, name);
            if next == end {
                break;
            }
            end = next;
            while self.at(end) == '.' && name(self.at(end + 1)) {
                end = self.run(end + 1, name);
                is_file = true;
            }
            if self.at(end) != '/' {
                break;
            }
        }
        (is_file && end > at + 1).then_some(end)
    }

    fn protocol(&self, at: usize) -> Option<usize> {
        let end = self.run(at, |c| c.is_ascii_alphabetic());
        (end > at && self.at(end) == ':' && self.at(end + 1) == '/' && self.at(end + 2) == '/').then_some(end + 3)
    }

    fn email(&self, at: usize) -> Option<usize> {
        if !self.at(at).is_ascii_alphanumeric() {
            return None;
        }
        let end = self.run(at, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if self.at(end) != '@' {
            return None;
        }
        self.host(end + 1).map(|h| h.0)
    }

    fn tag(&self, at: usize) -> Option<usize> {
        if self.at(at + 1) == '!' && self.at(at + 2) == '-' && self.at(at + 3) == '-' {
            return (at + 4..self.text.len()).find(|i| self.at(*i) == '-' && self.at(i + 1) == '-' && self.at(i + 2) == '>').map(|i| i + 3);
        }
        let start = if matches!(self.at(at + 1), '/' | '!' | '?') { at + 2 } else { at + 1 };
        if !matches!(self.at(start), 'a'..='z' | 'A'..='Z' | '_' | ':') {
            return None;
        }
        let mut quote = None;
        for i in start..self.text.len() {
            match (self.at(i), quote) {
                (c, Some(q)) if c == q => quote = None,
                (_, Some(_)) => {}
                (c @ ('"' | '\''), None) => quote = Some(c),
                ('>', None) => return Some(i + 1),
                ('<', None) => return None,
                _ => {}
            }
        }
        None
    }

    fn entity(&self, at: usize) -> Option<usize> {
        let (from, end) = match (self.at(at + 1), self.at(at + 2)) {
            ('#', 'x' | 'X') => (at + 3, self.run(at + 3, |c| c.is_ascii_hexdigit())),
            ('#', _) => (at + 2, self.run(at + 2, |c| c.is_ascii_digit())),
            (c, _) if c.is_ascii_alphabetic() || matches!(c, '_' | ':') => {
                (at + 1, self.run(at + 1, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':')))
            }
            _ => return None,
        };
        (end > from && self.at(end) == ';').then_some(end + 1)
    }
}

struct Word {
    kind: Kind,
    end: usize,
    /// The parts between hyphens
    parts: Vec<(usize, usize)>,
}
