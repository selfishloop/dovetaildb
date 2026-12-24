//! Full-text search in a document: words, queries, rank and snippets.

pub const BM25_K1: f64 = 1.2;
pub const BM25_B: f64 = 0.75;

/// Normalizes a single Unicode character into lowercase for FTS tokenization
/// (handles Turkish `'İ' -> 'i'`, `'Ş' -> 'ş'`, `'Ğ' -> 'ğ'`, `'Ü' -> 'ü'`, `'Ö' -> 'ö'`, `'Ç' -> 'ç'`).
#[inline(always)]
pub fn push_normalized_char(out: &mut String, ch: char) {
    if ch.is_ascii() {
        out.push(ch.to_ascii_lowercase());
        return;
    }
    match ch {
        'İ' => out.push('i'),
        'ı' => out.push('ı'),
        'Ş' | 'ş' => out.push('ş'),
        'Ğ' | 'ğ' => out.push('ğ'),
        'Ü' | 'ü' => out.push('ü'),
        'Ö' | 'ö' => out.push('ö'),
        'Ç' | 'ç' => out.push('ç'),
        c => {
            for lc in c.to_lowercase() {
                if lc != '\u{0307}' {
                    out.push(lc);
                }
            }
        }
    }
}

/// Tokenizes `text` into ordered normalized lowercase terms (preserving positions for phrase search).
pub fn tokenize_fts(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            push_normalized_char(&mut cur, ch);
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Zero-copy fast tokenization into a reusable token buffer, invoking `on_token(term, pos)` for each token.
/// Single-pass ASCII fast path borrows lowercase tokens directly from `text` with ZERO copies,
/// falling back seamlessly to Turkish/Unicode folding if any byte >= 0x80 is encountered!
#[inline]
pub fn for_each_token<F>(text: &str, buf: &mut String, mut on_token: F) -> u32
where
    F: FnMut(&str, u32),
{
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut pos = 0u32;

    while i < len {
        let b = bytes[i];
        if b >= 0x80 {
            // Non-ASCII encountered: fall back to full Unicode tokenizer from the start
            // if we haven't emitted anything, or from byte `i` cleanly.
            buf.clear();
            for ch in text[i..].chars() {
                if ch.is_alphanumeric() {
                    push_normalized_char(buf, ch);
                } else if !buf.is_empty() {
                    on_token(buf.as_str(), pos);
                    pos = pos.saturating_add(1);
                    buf.clear();
                }
            }
            if !buf.is_empty() {
                on_token(buf.as_str(), pos);
                pos = pos.saturating_add(1);
                buf.clear();
            }
            return pos;
        }
        if b.is_ascii_alphanumeric() {
            let start = i;
            let mut has_upper = b.is_ascii_uppercase();
            i += 1;
            let mut hit_unicode = false;
            while i < len {
                let nb = bytes[i];
                if nb >= 0x80 {
                    hit_unicode = true;
                    break;
                }
                if nb.is_ascii_alphanumeric() {
                    if nb.is_ascii_uppercase() {
                        has_upper = true;
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            if hit_unicode {
                // Current token contains a non-ASCII char: restart this token with Unicode path
                i = start;
                buf.clear();
                for ch in text[i..].chars() {
                    if ch.is_alphanumeric() {
                        push_normalized_char(buf, ch);
                    } else if !buf.is_empty() {
                        on_token(buf.as_str(), pos);
                        pos = pos.saturating_add(1);
                        buf.clear();
                    }
                }
                if !buf.is_empty() {
                    on_token(buf.as_str(), pos);
                    pos = pos.saturating_add(1);
                    buf.clear();
                }
                return pos;
            }
            if !has_upper {
                // Zero-copy slice directly from `text`!
                on_token(&text[start..i], pos);
            } else {
                buf.clear();
                for &tb in &bytes[start..i] {
                    buf.push(tb.to_ascii_lowercase() as char);
                }
                on_token(buf.as_str(), pos);
            }
            pos = pos.saturating_add(1);
        } else {
            i += 1;
        }
    }
    pos
}

// ============================================================================
// Query DSL Parser (`AND`, `OR |`, `-exclude`, `prefix*`, `"exact phrase"`)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FtsNode {
    Term(String),
    Prefix(String),
    Phrase(Vec<String>),
    Not(Box<FtsNode>),
    And(Vec<FtsNode>),
    Or(Vec<FtsNode>),
}

#[derive(Debug, Clone)]
enum QTok {
    Word(String),
    Prefix(String),
    Phrase(Vec<String>),
    And,
    Or,
    Not,
    LParen,
    RParen,
}

fn lex_fts_query(q: &str) -> Vec<QTok> {
    let mut out = Vec::new();
    let chars: Vec<char> = q.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '(' => {
                out.push(QTok::LParen);
                i += 1;
            }
            ')' => {
                out.push(QTok::RParen);
                i += 1;
            }
            '&' => {
                out.push(QTok::And);
                i += 1;
            }
            '|' => {
                out.push(QTok::Or);
                i += 1;
            }
            '-' | '!' => {
                out.push(QTok::Not);
                i += 1;
            }
            '"' => {
                i += 1;
                let mut inner = String::new();
                while i < chars.len() && chars[i] != '"' {
                    inner.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() && chars[i] == '"' {
                    i += 1;
                }
                let words = tokenize_fts(&inner);
                if words.len() == 1 {
                    out.push(QTok::Word(words.into_iter().next().unwrap()));
                } else if !words.is_empty() {
                    out.push(QTok::Phrase(words));
                }
            }
            _ if c.is_alphanumeric() => {
                let mut raw = String::new();
                while i < chars.len() && chars[i].is_alphanumeric() {
                    push_normalized_char(&mut raw, chars[i]);
                    i += 1;
                }
                let is_prefix = i < chars.len() && chars[i] == '*';
                if is_prefix {
                    i += 1;
                    out.push(QTok::Prefix(raw));
                } else if raw == "and" && !out.is_empty() {
                    out.push(QTok::And);
                } else if raw == "or" && !out.is_empty() {
                    out.push(QTok::Or);
                } else if raw == "not" {
                    out.push(QTok::Not);
                } else {
                    out.push(QTok::Word(raw));
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    out
}

/// Parsed Full-Text Search query supporting implicit/explicit `AND`, `OR`/`|`, `-exclude`/`NOT`,
/// `prefix*`, `"exact phrase"`, and parentheses `(a | b) & c`.
#[derive(Debug, Clone)]
pub struct FtsQuery {
    pub root: Option<FtsNode>,
}

impl FtsQuery {
    pub fn parse(q: &str) -> Self {
        let toks = lex_fts_query(q);
        if toks.is_empty() {
            return Self { root: None };
        }
        let mut pos = 0usize;
        let root = parse_or(&toks, &mut pos);
        Self { root }
    }

    pub fn positive_terms(&self) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        if let Some(ref r) = self.root {
            collect_positive_terms(r, &mut out);
        }
        out
    }
}

fn collect_positive_terms(n: &FtsNode, out: &mut Vec<(String, bool)>) {
    match n {
        FtsNode::Term(t) => out.push((t.clone(), false)),
        FtsNode::Prefix(p) => out.push((p.clone(), true)),
        FtsNode::Phrase(words) => {
            for w in words {
                out.push((w.clone(), false));
            }
        }
        FtsNode::Not(_) => {}
        FtsNode::And(v) | FtsNode::Or(v) => {
            for child in v {
                collect_positive_terms(child, out);
            }
        }
    }
}

fn parse_or(toks: &[QTok], pos: &mut usize) -> Option<FtsNode> {
    let mut parts = Vec::new();
    parts.push(parse_and(toks, pos)?);
    while *pos < toks.len() && matches!(toks[*pos], QTok::Or) {
        *pos += 1;
        if let Some(rhs) = parse_and(toks, pos) {
            parts.push(rhs);
        }
    }
    if parts.len() == 1 {
        parts.pop()
    } else {
        Some(FtsNode::Or(parts))
    }
}

fn parse_and(toks: &[QTok], pos: &mut usize) -> Option<FtsNode> {
    let mut parts = Vec::new();
    parts.push(parse_not(toks, pos)?);
    while *pos < toks.len() {
        match toks[*pos] {
            QTok::And => {
                *pos += 1;
                if let Some(rhs) = parse_not(toks, pos) {
                    parts.push(rhs);
                }
            }
            QTok::Or | QTok::RParen => break,
            _ => {
                if let Some(rhs) = parse_not(toks, pos) {
                    parts.push(rhs);
                } else {
                    break;
                }
            }
        }
    }
    if parts.len() == 1 {
        parts.pop()
    } else {
        Some(FtsNode::And(parts))
    }
}

fn parse_not(toks: &[QTok], pos: &mut usize) -> Option<FtsNode> {
    if *pos < toks.len() && matches!(toks[*pos], QTok::Not) {
        *pos += 1;
        let inner = parse_atom(toks, pos)?;
        return Some(FtsNode::Not(Box::new(inner)));
    }
    parse_atom(toks, pos)
}

fn parse_atom(toks: &[QTok], pos: &mut usize) -> Option<FtsNode> {
    if *pos >= toks.len() {
        return None;
    }
    match &toks[*pos] {
        QTok::Word(w) => {
            *pos += 1;
            Some(FtsNode::Term(w.clone()))
        }
        QTok::Prefix(p) => {
            *pos += 1;
            Some(FtsNode::Prefix(p.clone()))
        }
        QTok::Phrase(words) => {
            *pos += 1;
            Some(FtsNode::Phrase(words.clone()))
        }
        QTok::LParen => {
            *pos += 1;
            let inner = parse_or(toks, pos);
            if *pos < toks.len() && matches!(toks[*pos], QTok::RParen) {
                *pos += 1;
            }
            inner
        }
        _ => None,
    }
}

// ============================================================================
// Document-Level Evaluation (Match, Standalone BM25 Rank, Highlighted Snippet)
// ============================================================================

fn eval_node_on_tokens(node: &FtsNode, tokens: &[String]) -> bool {
    match node {
        FtsNode::Term(t) => tokens.iter().any(|w| w == t),
        FtsNode::Prefix(p) => tokens.iter().any(|w| w.starts_with(p.as_str())),
        FtsNode::Phrase(words) => {
            if words.is_empty() || words.len() > tokens.len() {
                return false;
            }
            tokens.windows(words.len()).any(|win| win == words.as_slice())
        }
        FtsNode::Not(inner) => !eval_node_on_tokens(inner, tokens),
        FtsNode::And(parts) => parts.iter().all(|p| eval_node_on_tokens(p, tokens)),
        FtsNode::Or(parts) => parts.iter().any(|p| eval_node_on_tokens(p, tokens)),
    }
}

/// Evaluates an FTS query string directly against a text document.
pub fn fts_match_doc(text: &str, query_str: &str) -> bool {
    let q = FtsQuery::parse(query_str);
    let Some(ref root) = q.root else {
        return false;
    };
    let tokens = tokenize_fts(text);
    eval_node_on_tokens(root, &tokens)
}

/// Computes a standalone document-level Okapi BM25 score for `text` against `query_str`.
pub fn fts_rank_doc(text: &str, query_str: &str) -> f64 {
    let q = FtsQuery::parse(query_str);
    let Some(ref root) = q.root else {
        return 0.0;
    };
    let tokens = tokenize_fts(text);
    if !eval_node_on_tokens(root, &tokens) {
        return 0.0;
    }
    let dl = tokens.len().max(1) as f64;
    let avgdl = 32.0;
    let mut score = 0.0f64;
    for (term, is_prefix) in q.positive_terms() {
        let tf = if is_prefix {
            tokens.iter().filter(|w| w.starts_with(term.as_str())).count() as f64
        } else {
            tokens.iter().filter(|w| **w == term).count() as f64
        };
        if tf > 0.0 {
            let idf = 1.0 + (term.len() as f64 * 0.15);
            let norm =
                tf * (BM25_K1 + 1.0) / (tf + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avgdl)));
            score += idf * norm;
        }
    }
    score
}

/// Generates a highlighted `<b>...</b>` snippet around the first matching query term in `text`.
pub fn fts_snippet_doc(text: &str, query_str: &str) -> String {
    let q = FtsQuery::parse(query_str);
    let terms = q.positive_terms();
    if terms.is_empty() || text.is_empty() {
        return text.chars().take(140).collect();
    }

    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    let mut start: Option<usize> = None;
    let mut norm = String::new();
    for (byte_idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(byte_idx);
            }
            push_normalized_char(&mut norm, ch);
        } else if let Some(s) = start.take() {
            spans.push((s, byte_idx, std::mem::take(&mut norm)));
        }
    }
    if let Some(s) = start {
        spans.push((s, text.len(), norm));
    }

    let matches_term = |w: &str| -> bool {
        terms.iter().any(|(t, is_p)| {
            if *is_p {
                w.starts_with(t.as_str())
            } else {
                w == t
            }
        })
    };

    let first_hit = spans
        .iter()
        .find(|(_, _, w)| matches_term(w))
        .map(|(s, _, _)| *s)
        .unwrap_or(0);

    let mut win_start = first_hit.saturating_sub(45);
    while win_start > 0 && !text.is_char_boundary(win_start) {
        win_start -= 1;
    }
    let mut win_end = (win_start + 140).min(text.len());
    while win_end < text.len() && !text.is_char_boundary(win_end) {
        win_end += 1;
    }

    let mut out = String::with_capacity(180);
    if win_start > 0 {
        out.push_str("...");
    }
    let mut cursor = win_start;
    for (s, e, w) in &spans {
        if *e <= win_start || *s >= win_end {
            continue;
        }
        let seg_s = (*s).max(win_start);
        let seg_e = (*e).min(win_end);
        if seg_s > cursor {
            out.push_str(&text[cursor..seg_s]);
        }
        if matches_term(w) {
            out.push_str("<b>");
            out.push_str(&text[seg_s..seg_e]);
            out.push_str("</b>");
        } else {
            out.push_str(&text[seg_s..seg_e]);
        }
        cursor = seg_e;
    }
    if cursor < win_end {
        out.push_str(&text[cursor..win_end]);
    }
    if win_end < text.len() {
        out.push_str("...");
    }
    out
}
