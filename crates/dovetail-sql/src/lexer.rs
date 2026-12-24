use dovetail_common::{DovetailError, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// A keyword or a name without quotes.
    Ident(String),
    /// A name in double quotes, which is never a keyword.
    Quoted(String),
    String(String),
    /// `X'..'` and `B'..'`, as the text of a `bytea`.
    HexString(String),
    /// Digits with an optional fraction and exponent, as written.
    Number(String),
    /// `$1`, `?1`, or `?`, which is numbered automatically.
    Param(usize),
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Dot,
    Semicolon,
    Colon,
    DoubleColon,
    /// Any operator, for example `+` or `->>`. `!=` is given as `<>`.
    Op(&'static str),
    Eof,
}

/// Longer ones first, so that the first match is the right one.
const OPERATORS: &[&str] = &[
    "!~~*", "!~~", "<->", "->>", "#>>", "!~*", "~~*", "||/", "<=>", "->", "#>", "#-", "@>", "<@", "@?", "@@", "?|", "?&", "||", "|/", "&&", "!!",
    "<<", ">>", "<=", ">=", "<>", "!=", "==", "=>", ":=", "~*", "!~", "~~", "^@", "+", "-", "*", "/", "%", "^", "=",
    "<", ">", "~", "&", "|", "#", "@", "!", "?",
];

/// Where each token starts, for messages.
pub fn tokenize(sql: &str) -> Result<Vec<Token>> {
    Ok(tokenize_with_offsets(sql)?.0)
}

pub fn tokenize_with_offsets(sql: &str) -> Result<(Vec<Token>, Vec<usize>)> {
    let mut lexer = Lexer { sql, at: 0 };
    let mut tokens = Vec::with_capacity(sql.len() / 4 + 4);
    let mut offsets = Vec::with_capacity(sql.len() / 4 + 4);
    let mut next_param = 1;
    loop {
        let crossed_line = lexer.skip_space()?;
        let start = lexer.at;
        let token = match lexer.token(&tokens)? {
            Token::Param(0) => {
                next_param += 1;
                Token::Param(next_param - 1)
            }
            // Strings that are on different lines with nothing in between are one string.
            Token::String(more) if crossed_line => {
                if let Some(Token::String(s)) = tokens.last_mut() {
                    s.push_str(&more);
                    continue;
                }
                Token::String(more)
            }
            token => token,
        };
        let end = token == Token::Eof;
        tokens.push(token);
        offsets.push(start);
        if end {
            return Ok((tokens, offsets));
        }
    }
}

struct Lexer<'a> {
    sql: &'a str,
    at: usize,
}

impl Lexer<'_> {
    fn rest(&self) -> &str {
        &self.sql[self.at..]
    }

    fn byte(&self, ahead: usize) -> u8 {
        self.sql.as_bytes().get(self.at + ahead).copied().unwrap_or(0)
    }

    fn take_while(&mut self, f: impl Fn(char) -> bool) -> String {
        let rest = self.rest();
        let len = rest.find(|c| !f(c)).unwrap_or(rest.len());
        let text = rest[..len].to_owned();
        self.at += len;
        text
    }

    /// Skips spaces and comments; true if there was a line break.
    fn skip_space(&mut self) -> Result<bool> {
        let mut line = false;
        loop {
            let c = self.rest().chars().next().unwrap_or('\0');
            if c.is_whitespace() || c == '\u{feff}' {
                line |= c == '\n';
                self.at += c.len_utf8();
            } else if self.rest().starts_with("--") {
                self.take_while(|c| c != '\n');
            } else if self.rest().starts_with("/*") {
                let mut depth = 0;
                loop {
                    if self.rest().starts_with("/*") {
                        depth += 1;
                        self.at += 2;
                    } else if self.rest().starts_with("*/") {
                        depth -= 1;
                        self.at += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        let c = self.rest().chars().next();
                        self.at += c.ok_or_else(|| DovetailError::syntax("unterminated /* comment"))?.len_utf8();
                    }
                }
            } else {
                return Ok(line);
            }
        }
    }

    fn token(&mut self, before: &[Token]) -> Result<Token> {
        let c = self.byte(0);
        let simple = match c {
            0 if self.rest().is_empty() => return Ok(Token::Eof),
            b'(' => Some(Token::LParen),
            b')' => Some(Token::RParen),
            b'[' => Some(Token::LBracket),
            b']' => Some(Token::RBracket),
            b',' => Some(Token::Comma),
            b';' => Some(Token::Semicolon),
            b'.' if !self.byte(1).is_ascii_digit() => Some(Token::Dot),
            _ => None,
        };
        if let Some(token) = simple {
            self.at += 1;
            return Ok(token);
        }
        if c.is_ascii_digit() || c == b'.' {
            return self.number();
        }
        if self.byte(1) == b'\'' {
            match c {
                b'e' | b'E' => {
                    self.at += 1;
                    return self.escaped_string().map(Token::String);
                }
                b'n' | b'N' => self.at += 1,
                b'x' | b'X' => {
                    self.at += 1;
                    return Ok(Token::HexString(format!("\\x{}", self.string('\'')?)));
                }
                b'b' | b'B' => return Err(DovetailError::unsupported("a bit string")),
                _ => {}
            }
        }
        if c | 32 == b'u' && self.byte(1) == b'&' && matches!(self.byte(2), b'\'' | b'"') {
            let quote = self.byte(2) as char;
            self.at += 2;
            let text = unescape_unicode(&self.string(quote)?)?;
            return Ok(if quote == '"' { Token::Quoted(text) } else { Token::String(text) });
        }
        if self.byte(0) == b'\'' {
            return self.string('\'').map(Token::String);
        }
        if c == b'"' {
            let name = self.string('"')?;
            if name.is_empty() {
                return Err(DovetailError::syntax("zero-length delimited identifier"));
            }
            return Ok(Token::Quoted(name));
        }
        if c == b'$' {
            return self.dollar();
        }
        if c == b'?' {
            if self.byte(1).is_ascii_digit() {
                self.at += 1;
                return self.param();
            }
            // After a value it is the operator for the keys of a JSON object.
            let after_value = match before.last() {
                Some(Token::Ident(word)) => !crate::parser::is_reserved(word) || word.eq_ignore_ascii_case("end"),
                Some(Token::Quoted(_) | Token::RParen | Token::RBracket | Token::String(_)) => true,
                _ => false,
            };
            if !after_value {
                self.at += 1;
                return Ok(Token::Param(0));
            }
        }
        if self.rest().starts_with("::") {
            self.at += 2;
            return Ok(Token::DoubleColon);
        }
        let c = self.rest().chars().next().unwrap();
        if c.is_alphabetic() || c == '_' {
            // Names are in lower case unless they are quoted.
            return Ok(Token::Ident(self.take_while(|c| c.is_alphanumeric() || c == '_' || c == '$').to_ascii_lowercase()));
        }
        if let Some(op) = OPERATORS.iter().find(|op| self.rest().starts_with(**op)) {
            self.at += op.len();
            return Ok(Token::Op(match *op {
                "!=" => "<>",
                "==" => "=",
                op => op,
            }));
        }
        if c == ':' {
            self.at += 1;
            return Ok(Token::Colon);
        }
        Err(DovetailError::syntax(format!("syntax error at or near \"{c}\"")))
    }

    fn number(&mut self) -> Result<Token> {
        let start = self.at;
        let digit = |c: char| c.is_ascii_digit() || c == '_';
        if self.byte(0) == b'0' && matches!(self.byte(1) | 32, b'x' | b'o' | b'b') {
            let radix = match self.byte(1) | 32 {
                b'x' => 16,
                b'o' => 8,
                _ => 2,
            };
            self.at += 2;
            let digits = self.take_while(|c| c.is_ascii_alphanumeric() || c == '_').replace('_', "");
            let n = i64::from_str_radix(&digits, radix)
                .map_err(|_| DovetailError::syntax(format!("invalid number \"{}\"", &self.sql[start..self.at])))?;
            return Ok(Token::Number(n.to_string()));
        }
        self.take_while(digit);
        if self.byte(0) == b'.' && self.byte(1) != b'.' {
            self.at += 1;
            self.take_while(digit);
        }
        if self.byte(0) | 32 == b'e' {
            let signed = matches!(self.byte(1), b'+' | b'-') as usize;
            if self.byte(1 + signed).is_ascii_digit() {
                self.at += 1 + signed;
                self.take_while(digit);
            }
        }
        let text = &self.sql[start..self.at];
        let next = self.rest().chars().next().unwrap_or(' ');
        if next.is_alphanumeric() || next == '_' || text.ends_with('_') || text.contains("__") {
            return Err(DovetailError::syntax(format!("trailing junk after numeric literal at or near \"{text}{next}\"")));
        }
        Ok(Token::Number(text.replace('_', "")))
    }

    fn param(&mut self) -> Result<Token> {
        let digits = self.take_while(|c| c.is_ascii_digit());
        match digits.parse::<usize>() {
            Ok(n) if (1..=65535).contains(&n) => Ok(Token::Param(n)),
            _ => Err(DovetailError::sql("42P02", format!("there is no parameter ${digits}"))),
        }
    }

    /// Text between `quote`s, in which two of them stand for one.
    fn string(&mut self, quote: char) -> Result<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let rest = self.rest();
            let Some(end) = rest.find(quote) else {
                return Err(DovetailError::syntax(if quote == '"' {
                    "unterminated quoted identifier"
                } else {
                    "unterminated quoted string"
                }));
            };
            out.push_str(&rest[..end]);
            self.at += end + 1;
            if self.byte(0) != quote as u8 {
                return Ok(out);
            }
            out.push(quote);
            self.at += 1;
        }
    }

    /// `E'..'` with backslash escapes; `self.at` is at the quote.
    fn escaped_string(&mut self) -> Result<String> {
        self.at += 1;
        let mut out = Vec::new();
        let invalid = || DovetailError::sql("22025", "invalid escape in string");
        loop {
            let c = self.rest().chars().next();
            let c = c.ok_or_else(|| DovetailError::syntax("unterminated quoted string"))?;
            self.at += c.len_utf8();
            if c == '\'' {
                if self.byte(0) != b'\'' {
                    break;
                }
                self.at += 1;
                out.push(b'\'');
            } else if c == '\\' {
                let c = self.rest().chars().next().ok_or_else(invalid)?;
                self.at += c.len_utf8();
                let (radix, len) = match c {
                    'x' => (16, 2),
                    'u' => (16, 4),
                    'U' => (16, 8),
                    '0'..='7' => {
                        self.at -= 1;
                        (8, 3)
                    }
                    _ => (0, 0),
                };
                if radix == 0 {
                    let c = match c {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        'b' => '\u{8}',
                        'f' => '\u{c}',
                        c => c,
                    };
                    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                    continue;
                }
                let found = self.rest().chars().take(len).take_while(|c| c.is_digit(radix)).count();
                if found == 0 || (len > 3 && found < len) {
                    return Err(invalid());
                }
                let n = u32::from_str_radix(&self.rest()[..found], radix).map_err(|_| invalid())?;
                self.at += found;
                if len > 3 {
                    let c = char::from_u32(n).ok_or_else(invalid)?;
                    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                } else {
                    out.push(n as u8);
                }
            } else {
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
        String::from_utf8(out)
            .ok()
            .filter(|s| !s.contains('\0'))
            .ok_or_else(|| DovetailError::sql("22021", "invalid byte sequence for encoding \"UTF8\""))
    }

    /// `$1` or `$tag$text$tag$`.
    fn dollar(&mut self) -> Result<Token> {
        self.at += 1;
        if self.byte(0).is_ascii_digit() {
            return self.param();
        }
        let tag = self.take_while(|c| c.is_alphanumeric() || c == '_');
        if self.byte(0) != b'$' {
            return Err(DovetailError::syntax("syntax error at or near \"$\""));
        }
        self.at += 1;
        let end = format!("${tag}$");
        let len = self.rest().find(&end);
        let len = len.ok_or_else(|| DovetailError::syntax("unterminated dollar-quoted string"))?;
        let text = self.rest()[..len].to_owned();
        self.at += len + end.len();
        Ok(Token::String(text))
    }
}

/// The text of `U&'..'`, where `\0061` and `\+000061` stand for characters.
fn unescape_unicode(text: &str) -> Result<String> {
    let invalid = || DovetailError::syntax("invalid Unicode escape");
    let mut out = String::new();
    let mut rest = text;
    let mut high = None;
    while let Some(at) = rest.find('\\') {
        if high.is_some() && at > 0 {
            return Err(invalid());
        }
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if rest.starts_with('\\') {
            out.push('\\');
            rest = &rest[1..];
            continue;
        }
        let (skip, len) = if rest.starts_with('+') { (1, 6) } else { (0, 4) };
        let digits = rest.get(skip..skip + len).filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit())).ok_or_else(invalid)?;
        let code = u32::from_str_radix(digits, 16).map_err(|_| invalid())?;
        rest = &rest[skip + len..];
        let code = match (high.take(), code) {
            (None, 0xD800..=0xDBFF) => {
                high = Some(code);
                continue;
            }
            (Some(first), 0xDC00..=0xDFFF) => 0x10000 + ((first - 0xD800) << 10) + (code - 0xDC00),
            (Some(_), _) => return Err(invalid()),
            (None, code) => code,
        };
        out.push(char::from_u32(code).filter(|c| *c != '\0').ok_or_else(invalid)?);
    }
    if high.is_some() {
        return Err(invalid());
    }
    Ok(out + rest)
}

/// SQL text for tokens, for expressions that are stored in the catalog.
pub fn tokens_to_sql(tokens: &[Token]) -> String {
    let mut out = String::new();
    let mut before = &Token::LParen;
    for token in tokens {
        let glued = matches!(token, Token::Dot | Token::Comma | Token::RParen | Token::DoubleColon | Token::Semicolon)
            || matches!(token, Token::LBracket | Token::RBracket)
            || matches!(before, Token::Dot | Token::LParen | Token::DoubleColon | Token::LBracket)
            || matches!((before, token), (Token::Ident(word), Token::LParen) if !crate::parser::is_reserved(word));
        if !glued {
            out.push(' ');
        }
        match token {
            Token::Ident(s) | Token::Number(s) => out.push_str(s),
            Token::Quoted(s) => out.push_str(&format!("\"{}\"", s.replace('"', "\"\""))),
            Token::String(s) => out.push_str(&format!("'{}'", s.replace('\'', "''"))),
            Token::HexString(s) => out.push_str(&format!("X'{}'", &s[2..])),
            Token::Param(n) => out.push_str(&format!("${n}")),
            Token::Op(op) => out.push_str(op),
            Token::LParen => out.push('('),
            Token::RParen => out.push(')'),
            Token::LBracket => out.push('['),
            Token::RBracket => out.push(']'),
            Token::Comma => out.push(','),
            Token::Dot => out.push('.'),
            Token::Semicolon => out.push(';'),
            Token::Colon => out.push(':'),
            Token::DoubleColon => out.push_str("::"),
            Token::Eof => {}
        }
        before = token;
    }
    out
}
