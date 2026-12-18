use dovetail_common::{DovetailError, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Identifiers & Literals
    Ident(String),
    String(String),
    Int(i64),
    Float(f64),
    Param(usize), // $1, ?1, or auto-numbered ?

    // Punctuation
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Dot,
    Semicolon,

    // Comparison & Arithmetic Operators
    Eq,
    Ne, // != or <>
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    DoubleColon, // ::

    // PostgreSQL JSONB & Concat Operators
    Arrow,          // ->
    DoubleArrow,    // ->>
    HashArrow,      // #>
    HashDoubleArrow,// #>>
    HashMinus,      // #-
    Contains,       // @>
    ContainedBy,    // <@
    PathExists,     // @?
    PathMatch,      // @@
    Question,       // ?
    QuestionPipe,   // ?|
    QuestionAmp,    // ?&
    Concat,         // ||
    Tilde,          // ~
    TildeStar,      // ~*
    NotTilde,       // !~
    NotTildeStar,   // !~*

    Eof,
}

pub fn tokenize(sql: &str) -> Result<Vec<Token>> {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut tokens = Vec::with_capacity(sql.len() / 4 + 4);
    let mut auto_param_idx = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\n' | b'\r' => {
                i += 1;
            }
            // Line comment --
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            // Block comment /* ... */
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'[' => {
                tokens.push(Token::LBracket);
                i += 1;
            }
            b']' => {
                tokens.push(Token::RBracket);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b'.' => {
                tokens.push(Token::Dot);
                i += 1;
            }
            b';' => {
                tokens.push(Token::Semicolon);
                i += 1;
            }
            b'+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            b'*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            b'/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            b'%' => {
                tokens.push(Token::Percent);
                i += 1;
            }
            b'=' => {
                tokens.push(Token::Eq);
                i += 1;
            }
            b'!' if bytes.get(i + 1) == Some(&b'=') => {
                tokens.push(Token::Ne);
                i += 2;
            }
            b'!' if bytes.get(i + 1) == Some(&b'~') => {
                if bytes.get(i + 2) == Some(&b'*') {
                    tokens.push(Token::NotTildeStar);
                    i += 3;
                } else {
                    tokens.push(Token::NotTilde);
                    i += 2;
                }
            }
            b'~' => {
                if bytes.get(i + 1) == Some(&b'*') {
                    tokens.push(Token::TildeStar);
                    i += 2;
                } else {
                    tokens.push(Token::Tilde);
                    i += 1;
                }
            }
            b':' if bytes.get(i + 1) == Some(&b':') => {
                tokens.push(Token::DoubleColon);
                i += 2;
            }
            b'|' if bytes.get(i + 1) == Some(&b'|') => {
                tokens.push(Token::Concat);
                i += 2;
            }
            b'-' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    if bytes.get(i + 2) == Some(&b'>') {
                        tokens.push(Token::DoubleArrow);
                        i += 3;
                    } else {
                        tokens.push(Token::Arrow);
                        i += 2;
                    }
                } else {
                    tokens.push(Token::Minus);
                    i += 1;
                }
            }
            b'#' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    if bytes.get(i + 2) == Some(&b'>') {
                        tokens.push(Token::HashDoubleArrow);
                        i += 3;
                    } else {
                        tokens.push(Token::HashArrow);
                        i += 2;
                    }
                } else if bytes.get(i + 1) == Some(&b'-') {
                    tokens.push(Token::HashMinus);
                    i += 2;
                } else {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Unexpected '#' at offset {}",
                        i
                    )));
                }
            }
            b'@' => match bytes.get(i + 1) {
                Some(&b'>') => {
                    tokens.push(Token::Contains);
                    i += 2;
                }
                Some(&b'?') => {
                    tokens.push(Token::PathExists);
                    i += 2;
                }
                Some(&b'@') => {
                    tokens.push(Token::PathMatch);
                    i += 2;
                }
                _ => {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Unexpected '@' at offset {}",
                        i
                    )));
                }
            },
            b'<' => match bytes.get(i + 1) {
                Some(&b'=') => {
                    tokens.push(Token::Le);
                    i += 2;
                }
                Some(&b'>') => {
                    tokens.push(Token::Ne);
                    i += 2;
                }
                Some(&b'@') => {
                    tokens.push(Token::ContainedBy);
                    i += 2;
                }
                _ => {
                    tokens.push(Token::Lt);
                    i += 1;
                }
            },
            b'>' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    tokens.push(Token::Ge);
                    i += 2;
                } else {
                    tokens.push(Token::Gt);
                    i += 1;
                }
            }
            b'?' => match bytes.get(i + 1) {
                Some(&b'|') => {
                    tokens.push(Token::QuestionPipe);
                    i += 2;
                }
                Some(&b'&') => {
                    tokens.push(Token::QuestionAmp);
                    i += 2;
                }
                Some(&c) if c.is_ascii_digit() => {
                    // SQLite-style numbered parameter ?1, ?2
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    let num: usize = sql[start..i].parse().map_err(|_| {
                        DovetailError::InvalidArgument("Invalid parameter number".into())
                    })?;
                    tokens.push(Token::Param(num));
                }
                _ => {
                    // Disambiguate PostgreSQL `?` JSON key-exists operator vs `?` SQL parameter:
                    // If previous token is an expression value (Ident, RParen, String, Param), treat as `?` operator!
                    // Otherwise (after =, (, ,, WHERE, etc.) treat as positional parameter!
                    let is_after_expr = matches!(
                        tokens.last(),
                        Some(Token::Ident(s)) if !is_clause_keyword(s)
                    ) || matches!(
                        tokens.last(),
                        Some(Token::RParen | Token::String(_))
                    );
                    if is_after_expr {
                        tokens.push(Token::Question);
                    } else {
                        tokens.push(Token::Param(auto_param_idx));
                        auto_param_idx += 1;
                    }
                    i += 1;
                }
            },
            b'$' if bytes.get(i + 1).is_some_and(|c| c.is_ascii_digit()) => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let num: usize = sql[start..i].parse().map_err(|_| {
                    DovetailError::InvalidArgument("Invalid $N parameter number".into())
                })?;
                tokens.push(Token::Param(num));
            }
            b'\'' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            s.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = sql[i..].chars().next().unwrap();
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(DovetailError::InvalidArgument(
                        "Unterminated SQL string literal".into(),
                    ));
                }
                tokens.push(Token::String(s));
            }
            b'"' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(DovetailError::InvalidArgument(
                        "Unterminated double-quoted identifier".into(),
                    ));
                }
                tokens.push(Token::Ident(sql[start..i].to_owned()));
                i += 1;
            }
            b'0'..=b'9' => {
                let start = i;
                let mut is_float = false;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
                    is_float = true;
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if matches!(bytes.get(i), Some(b'e' | b'E')) {
                    is_float = true;
                    i += 1;
                    if matches!(bytes.get(i), Some(b'+' | b'-')) {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let raw = &sql[start..i];
                if is_float {
                    let f: f64 = raw.parse().map_err(|_| {
                        DovetailError::InvalidArgument(format!("Invalid float literal '{}'", raw))
                    })?;
                    tokens.push(Token::Float(f));
                } else {
                    let n: i64 = raw.parse().map_err(|_| {
                        DovetailError::InvalidArgument(format!("Invalid int literal '{}'", raw))
                    })?;
                    tokens.push(Token::Int(n));
                }
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                {
                    i += 1;
                }
                tokens.push(Token::Ident(sql[start..i].to_owned()));
            }
            other => {
                return Err(DovetailError::InvalidArgument(format!(
                    "Unexpected character '{}' at offset {}",
                    other as char, i
                )));
            }
        }
    }

    tokens.push(Token::Eof);
    Ok(tokens)
}

fn is_clause_keyword(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "SELECT"
            | "WHERE"
            | "AND"
            | "OR"
            | "NOT"
            | "ON"
            | "HAVING"
            | "VALUES"
            | "SET"
            | "IN"
            | "LIKE"
            | "ILIKE"
            | "BETWEEN"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "CASE"
            | "LIMIT"
            | "OFFSET"
    )
}
