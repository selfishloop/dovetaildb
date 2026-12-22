use std::cmp::Ordering;
use std::collections::HashMap;

use dovetail_common::{Lsn, Result};
use dovetail_storage::BTree;

use crate::exec::hash_join::FxHashMap;
use crate::json_index::EntrySet;

/// B+Tree key prefix for packed positional FTS posting lists:
/// Key: `[0x01 | term_utf8]` -> Value: packed delta-varint posting list (sorted by `pk`).
const FTS_POSTING_PREFIX: u8 = 0x01;
/// B+Tree key for corpus statistics: `[0x00, 0x01]` -> `[total_docs: u64 LE | total_tokens: u64 LE]`.
const FTS_META_KEY: [u8; 2] = [0x00, 0x01];

const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

/// Normalizes a single Unicode character into lowercase for FTS tokenization
/// (handles Turkish `'İ' -> 'i'`, `'Ş' -> 'ş'`, `'Ğ' -> 'ğ'`, `'Ü' -> 'ü'`, `'Ö' -> 'ö'`, `'Ç' -> 'ç'`).
#[inline(always)]
fn push_normalized_char(out: &mut String, ch: char) {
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
fn for_each_token<F>(text: &str, buf: &mut String, mut on_token: F) -> u32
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
// Varint Encoding & Packed Positional Posting Lists
// ============================================================================

#[inline(always)]
fn encode_varint_u64(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline(always)]
fn decode_varint_u64(buf: &[u8], pos: &mut usize) -> u64 {
    let mut out = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        out |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            break;
        }
        shift += 7;
    }
    out
}

#[inline(always)]
fn pk_to_ordered_u64(pk: i64) -> u64 {
    (pk as u64) ^ (1u64 << 63)
}

#[inline(always)]
fn ordered_u64_to_pk(u: u64) -> i64 {
    (u ^ (1u64 << 63)) as i64
}

/// One posting inside a term's inverted list: `(pk, doc_len, sorted token positions)`.
#[derive(Debug, Clone)]
struct Posting {
    pk: i64,
    doc_len: u32,
    positions: Vec<u32>,
}

/// Compact packed binary format for a term's posting list (sorted by `pk` ascending):
/// `[count: u32 LE]` followed by `count` entries:
///   `pk_delta: varint u64` (delta over monotonic `pk_to_ordered_u64(pk)`)
///   `doc_len: varint u32`
///   `tf: varint u32` (= `positions.len()`)
///   `pos_deltas`: `tf` varint u32 deltas (`p[0]`, `p[1] - p[0]`, ...)
fn encode_posting_list(postings: &[Posting], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(4 + postings.len() * 6);
    out.extend_from_slice(&(postings.len() as u32).to_le_bytes());
    let mut prev_u = 0u64;
    for p in postings {
        let cur_u = pk_to_ordered_u64(p.pk);
        let delta = cur_u.wrapping_sub(prev_u);
        prev_u = cur_u;
        encode_varint_u64(delta, out);
        encode_varint_u64(p.doc_len as u64, out);
        encode_varint_u64(p.positions.len() as u64, out);
        let mut prev_pos = 0u32;
        for &tp in &p.positions {
            encode_varint_u64((tp - prev_pos) as u64, out);
            prev_pos = tp;
        }
    }
}

/// Fast full decode of a packed posting list (used for phrase queries and mutations).
fn decode_posting_list(buf: &[u8]) -> Vec<Posting> {
    if buf.len() < 4 {
        return Vec::new();
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(count);
    let mut pos = 4usize;
    let mut prev_u = 0u64;
    for _ in 0..count {
        if pos >= buf.len() {
            break;
        }
        let delta = decode_varint_u64(buf, &mut pos);
        prev_u = prev_u.wrapping_add(delta);
        let pk = ordered_u64_to_pk(prev_u);
        let doc_len = (decode_varint_u64(buf, &mut pos) as u32).max(1);
        let tf = decode_varint_u64(buf, &mut pos) as usize;
        let mut positions = Vec::with_capacity(tf);
        let mut prev_p = 0u32;
        for _ in 0..tf {
            let pd = decode_varint_u64(buf, &mut pos) as u32;
            prev_p = prev_p.wrapping_add(pd);
            positions.push(prev_p);
        }
        out.push(Posting {
            pk,
            doc_len,
            positions,
        });
    }
    out
}

/// Ultra-fast zero-position-allocation decode for non-phrase BM25 scoring with precomputed corpus `idf`:
/// skips position varints in-place and appends `(pk, bm25_score)` directly into `out`!
fn decode_and_score_posting_list_with_idf(
    buf: &[u8],
    idf: f64,
    avgdl: f64,
    out: &mut Vec<(i64, f64)>,
) {
    if buf.len() < 4 {
        return;
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    if count == 0 {
        return;
    }
    out.reserve(count);
    let mut pos = 4usize;
    let mut prev_u = 0u64;
    for _ in 0..count {
        if pos >= buf.len() {
            break;
        }
        let delta = decode_varint_u64(buf, &mut pos);
        prev_u = prev_u.wrapping_add(delta);
        let pk = ordered_u64_to_pk(prev_u);
        let doc_len = (decode_varint_u64(buf, &mut pos) as u32).max(1);
        let tf = decode_varint_u64(buf, &mut pos);
        // Skip `tf` position varints without allocating any Vec!
        for _ in 0..tf {
            while pos < buf.len() {
                let b = buf[pos];
                pos += 1;
                if (b & 0x80) == 0 {
                    break;
                }
            }
        }
        let tff = tf as f64;
        let norm = tff * (BM25_K1 + 1.0)
            / (tff + BM25_K1 * (1.0 - BM25_B + BM25_B * (doc_len as f64 / avgdl)));
        out.push((pk, idf * norm));
    }
}

#[inline]
fn posting_bucket_count(buf: &[u8]) -> u32 {
    if buf.len() < 4 {
        0
    } else {
        u32::from_le_bytes(buf[0..4].try_into().unwrap())
    }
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

// ============================================================================
// Persistent Packed Positional B+Tree Inverted Index + True Corpus BM25
// ============================================================================

/// 256 documents per FTS posting bucket (`ordered_pk >> 8`) so live INSERT/UPDATE/DELETE
/// stays O(1) (~1 KiB bucket) instead of O(N) rewriting a single giant overflow posting list!
const FTS_BUCKET_SHIFT: u32 = 8;

#[inline]
fn encode_term_prefix(term: &str) -> Vec<u8> {
    let tb = term.as_bytes();
    let mut key = Vec::with_capacity(1 + tb.len());
    key.push(FTS_POSTING_PREFIX);
    key.extend_from_slice(tb);
    key
}

#[inline]
fn encode_term_exact_prefix(term: &str) -> Vec<u8> {
    let tb = term.as_bytes();
    let mut key = Vec::with_capacity(2 + tb.len());
    key.push(FTS_POSTING_PREFIX);
    key.extend_from_slice(tb);
    key.push(0x00);
    key
}

#[inline]
fn encode_term_bucket_key(term: &str, bucket_hi: u64) -> Vec<u8> {
    let tb = term.as_bytes();
    let mut key = Vec::with_capacity(1 + tb.len() + 1 + 8);
    key.push(FTS_POSTING_PREFIX);
    key.extend_from_slice(tb);
    key.push(0x00);
    key.extend_from_slice(&bucket_hi.to_be_bytes());
    key
}

#[inline]
fn read_corpus_stats(tree: &BTree) -> Result<(u64, u64)> {
    if let Some(bytes) = tree.get(&FTS_META_KEY)? {
        if bytes.len() >= 16 {
            let docs = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
            let toks = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            return Ok((docs, toks));
        }
    }
    Ok((0, 0))
}

#[inline]
fn write_corpus_stats(tree: &BTree, total_docs: u64, total_tokens: u64, lsn: Lsn) -> Result<()> {
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&total_docs.to_le_bytes());
    buf[8..16].copy_from_slice(&total_tokens.to_le_bytes());
    tree.insert(&FTS_META_KEY, &buf, lsn, true)?;
    Ok(())
}

/// Indexes a single document's terms + positions into the 256-doc bucketed FTS B+Tree (O(1) per term!).
pub fn fts_index_document(tree: &BTree, pk_be: &[u8; 8], text: &str, lsn: Lsn) -> Result<()> {
    let pk = dovetail_storage::decode_i64_key(pk_be);
    let bucket_hi = pk_to_ordered_u64(pk) >> FTS_BUCKET_SHIFT;
    let mut term_positions: HashMap<String, Vec<u32>> = HashMap::new();
    let mut tok_buf = String::with_capacity(32);
    let doc_len = for_each_token(text, &mut tok_buf, |t, pos| {
        if let Some(v) = term_positions.get_mut(t) {
            v.push(pos);
        } else {
            term_positions.insert(t.to_owned(), vec![pos]);
        }
    });

    let mut enc_buf = Vec::new();
    for (term, positions) in term_positions {
        let key = encode_term_bucket_key(&term, bucket_hi);
        let mut list = match tree.get(&key)? {
            Some(existing) => decode_posting_list(&existing),
            None => Vec::with_capacity(1),
        };
        let new_p = Posting {
            pk,
            doc_len: doc_len.max(1),
            positions,
        };
        match list.binary_search_by_key(&pk, |p| p.pk) {
            Ok(idx) => list[idx] = new_p,
            Err(idx) => list.insert(idx, new_p),
        }
        encode_posting_list(&list, &mut enc_buf);
        tree.insert(&key, &enc_buf, lsn, true)?;
    }

    let (docs, toks) = read_corpus_stats(tree)?;
    write_corpus_stats(
        tree,
        docs.saturating_add(1),
        toks.saturating_add(doc_len as u64),
        lsn,
    )?;
    Ok(())
}

/// Adds the postings that the index should have for one document, for `integrity_check`.
pub(crate) fn add_expected_entries(pk_be: &[u8; 8], text: &str, entries: &mut EntrySet) {
    let pk = dovetail_storage::decode_i64_key(pk_be);
    let bucket_hi = pk_to_ordered_u64(pk) >> FTS_BUCKET_SHIFT;
    let mut terms: HashMap<String, Vec<u32>> = HashMap::new();
    let doc_len = for_each_token(text, &mut String::new(), |term, pos| {
        terms.entry(term.to_owned()).or_default().push(pos);
    });
    for (term, positions) in terms {
        let key = encode_term_bucket_key(&term, bucket_hi);
        entries.add(&(&key[..], pk, doc_len.max(1), positions));
    }
}

/// Adds the postings stored under one key of the index.
pub(crate) fn add_stored_entries(key: &[u8], value: &[u8], entries: &mut EntrySet) {
    if key == FTS_META_KEY {
        return; // Number of documents and terms: only affects the ranking.
    }
    for p in decode_posting_list(value) {
        entries.add(&(key, p.pk, p.doc_len, p.positions));
    }
}

/// Removes a document's stale postings from every term's 256-doc posting bucket (O(1) per term!).
pub fn fts_unindex_document(tree: &BTree, pk_be: &[u8; 8], text: &str, lsn: Lsn) -> Result<()> {
    let pk = dovetail_storage::decode_i64_key(pk_be);
    let bucket_hi = pk_to_ordered_u64(pk) >> FTS_BUCKET_SHIFT;
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut tok_buf = String::with_capacity(32);
    let doc_len = for_each_token(text, &mut tok_buf, |t, _| {
        if !seen.contains_key(t) {
            seen.insert(t.to_owned(), ());
        }
    });

    let mut enc_buf = Vec::new();
    for term in seen.keys() {
        let key = encode_term_bucket_key(term, bucket_hi);
        if let Some(existing) = tree.get(&key)? {
            let mut list = decode_posting_list(&existing);
            if let Ok(idx) = list.binary_search_by_key(&pk, |p| p.pk) {
                list.remove(idx);
                if list.is_empty() {
                    let _ = tree.delete(&key, lsn)?;
                } else {
                    encode_posting_list(&list, &mut enc_buf);
                    tree.insert(&key, &enc_buf, lsn, true)?;
                }
            }
        }
    }

    let (docs, toks) = read_corpus_stats(tree)?;
    write_corpus_stats(
        tree,
        docs.saturating_sub(1),
        toks.saturating_sub(doc_len as u64),
        lsn,
    )?;
    Ok(())
}

#[derive(Default)]
struct FtsBucketDelta {
    removes: Vec<i64>,
    adds: Vec<Posting>,
}

/// Applies a deduplicated batch of FTS document deltas `(pk, old_text, new_text)` where each `pk`
/// appears at most once. Groups all removes and adds by `(term, bucket_hi)` so every affected
/// 256-doc posting bucket is read, merged, and written AT MOST ONCE, and corpus stats are updated ONCE!
pub fn fts_apply_deltas<'a>(
    tree: &BTree,
    deltas: &[(i64, Option<&'a str>, Option<&'a str>)],
    lsn: Lsn,
) -> Result<()> {
    if deltas.is_empty() {
        return Ok(());
    }

    let mut term_to_id: FxHashMap<String, u32> =
        FxHashMap::with_capacity_and_hasher(256, Default::default());
    let mut term_names: Vec<String> = Vec::with_capacity(256);
    let mut buckets: FxHashMap<(u32, u64), FtsBucketDelta> =
        FxHashMap::with_capacity_and_hasher(512, Default::default());

    let mut tok_buf = String::with_capacity(64);
    let mut old_tids: Vec<u32> = Vec::with_capacity(64);
    let mut doc_toks: Vec<(u32, u32)> = Vec::with_capacity(64);
    let mut doc_delta: i64 = 0;
    let mut tok_delta: i64 = 0;

    let intern = |t: &str,
                  map: &mut FxHashMap<String, u32>,
                  names: &mut Vec<String>|
     -> u32 {
        if let Some(&id) = map.get(t) {
            id
        } else {
            let id = names.len() as u32;
            let owned = t.to_owned();
            map.insert(owned.clone(), id);
            names.push(owned);
            id
        }
    };

    for &(pk, old_opt, new_opt) in deltas {
        if old_opt == new_opt {
            continue;
        }
        let bucket_hi = pk_to_ordered_u64(pk) >> FTS_BUCKET_SHIFT;

        if let Some(old_text) = old_opt {
            old_tids.clear();
            let old_dl = for_each_token(old_text, &mut tok_buf, |t, _| {
                let tid = intern(t, &mut term_to_id, &mut term_names);
                old_tids.push(tid);
            });
            doc_delta -= 1;
            tok_delta -= old_dl as i64;
            if !old_tids.is_empty() {
                old_tids.sort_unstable();
                old_tids.dedup();
                for &tid in &old_tids {
                    buckets
                        .entry((tid, bucket_hi))
                        .or_default()
                        .removes
                        .push(pk);
                }
            }
        }

        if let Some(new_text) = new_opt {
            doc_toks.clear();
            let new_dl = for_each_token(new_text, &mut tok_buf, |t, pos| {
                let tid = intern(t, &mut term_to_id, &mut term_names);
                doc_toks.push((tid, pos));
            });
            doc_delta += 1;
            tok_delta += new_dl as i64;
            if !doc_toks.is_empty() {
                if doc_toks.len() > 1 {
                    doc_toks.sort_unstable();
                }
                let dl = new_dl.max(1);
                let n = doc_toks.len();
                let mut i = 0usize;
                while i < n {
                    let tid = doc_toks[i].0;
                    let mut j = i + 1;
                    while j < n && doc_toks[j].0 == tid {
                        j += 1;
                    }
                    let mut positions = Vec::with_capacity(j - i);
                    for k in i..j {
                        positions.push(doc_toks[k].1);
                    }
                    buckets
                        .entry((tid, bucket_hi))
                        .or_default()
                        .adds
                        .push(Posting {
                            pk,
                            doc_len: dl,
                            positions,
                        });
                    i = j;
                }
            }
        }
    }

    if buckets.is_empty() && doc_delta == 0 && tok_delta == 0 {
        return Ok(());
    }

    let mut work: Vec<(Vec<u8>, FtsBucketDelta)> = Vec::with_capacity(buckets.len());
    for ((tid, bhi), delta) in buckets {
        let key = encode_term_bucket_key(&term_names[tid as usize], bhi);
        work.push((key, delta));
    }
    work.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut key_arena: Vec<u8> = Vec::with_capacity(work.len() * 16);
    let mut val_arena: Vec<u8> = Vec::with_capacity(work.len() * 32);
    let mut spans: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(work.len());
    let mut to_delete: Vec<Vec<u8>> = Vec::new();
    let mut enc_buf: Vec<u8> = Vec::with_capacity(256);

    for (key, mut delta) in work {
        let existing = tree.get(&key)?;
        if existing.is_none() && delta.adds.is_empty() {
            continue;
        }
        if !delta.adds.is_empty() {
            delta.adds.sort_unstable_by_key(|p| p.pk);
        }
        if existing.is_none() {
            encode_posting_list(&delta.adds, &mut enc_buf);
            let ks = key_arena.len();
            key_arena.extend_from_slice(&key);
            let ke = key_arena.len();
            let vs = val_arena.len();
            val_arena.extend_from_slice(&enc_buf);
            let ve = val_arena.len();
            spans.push((ks, ke, vs, ve));
            continue;
        }

        let mut list = decode_posting_list(existing.as_ref().unwrap());
        if !delta.removes.is_empty() {
            delta.removes.sort_unstable();
            delta.removes.dedup();
            // Linear two-pointer removal in O(N + R)
            let mut r_idx = 0usize;
            let rem = &delta.removes;
            list.retain(|p| {
                while r_idx < rem.len() && rem[r_idx] < p.pk {
                    r_idx += 1;
                }
                !(r_idx < rem.len() && rem[r_idx] == p.pk)
            });
        }
        if !delta.adds.is_empty() {
            if list.is_empty() {
                list = delta.adds;
            } else {
                // Linear two-pointer merge/upsert of sorted `list` and sorted `delta.adds`
                let mut merged = Vec::with_capacity(list.len() + delta.adds.len());
                let mut li = list.into_iter().peekable();
                let mut ai = delta.adds.into_iter().peekable();
                while let (Some(lp), Some(ap)) = (li.peek(), ai.peek()) {
                    match lp.pk.cmp(&ap.pk) {
                        Ordering::Less => merged.push(li.next().unwrap()),
                        Ordering::Greater => merged.push(ai.next().unwrap()),
                        Ordering::Equal => {
                            let _ = li.next();
                            merged.push(ai.next().unwrap());
                        }
                    }
                }
                merged.extend(li);
                merged.extend(ai);
                list = merged;
            }
        }

        if list.is_empty() {
            to_delete.push(key);
        } else {
            encode_posting_list(&list, &mut enc_buf);
            let ks = key_arena.len();
            key_arena.extend_from_slice(&key);
            let ke = key_arena.len();
            let vs = val_arena.len();
            val_arena.extend_from_slice(&enc_buf);
            let ve = val_arena.len();
            spans.push((ks, ke, vs, ve));
        }
    }

    if !spans.is_empty() {
        tree.insert_batch(
            spans
                .iter()
                .map(|&(ks, ke, vs, ve)| (&key_arena[ks..ke], &val_arena[vs..ve])),
            lsn,
            true,
        )?;
    }
    for dk in &to_delete {
        let _ = tree.delete(dk, lsn)?;
    }

    if doc_delta != 0 || tok_delta != 0 {
        let (docs, toks) = read_corpus_stats(tree)?;
        let new_docs = (docs as i64).saturating_add(doc_delta).max(0) as u64;
        let new_toks = (toks as i64).saturating_add(tok_delta).max(0) as u64;
        write_corpus_stats(tree, new_docs, new_toks, lsn)?;
    }
    Ok(())
}

/// Encodes a flat sorted `(pk, doc_len, pos)` slice directly into packed delta-varint posting format
/// with ZERO per-posting `Vec<u32>` allocations!
fn encode_flat_postings(flat: &[(i64, u32, u32)], out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&0u32.to_le_bytes()); // count placeholder
    let mut doc_count = 0u32;
    let mut prev_u = 0u64;
    let mut i = 0usize;
    while i < flat.len() {
        let pk = flat[i].0;
        let dl = flat[i].1;
        let mut j = i + 1;
        while j < flat.len() && flat[j].0 == pk {
            j += 1;
        }
        let tf = (j - i) as u64;
        let cur_u = pk_to_ordered_u64(pk);
        encode_varint_u64(cur_u.wrapping_sub(prev_u), out);
        prev_u = cur_u;
        encode_varint_u64(dl as u64, out);
        encode_varint_u64(tf, out);
        let mut prev_p = 0u32;
        for k in i..j {
            let p = flat[k].2;
            encode_varint_u64((p - prev_p) as u64, out);
            prev_p = p;
        }
        doc_count += 1;
        i = j;
    }
    out[start..start + 4].copy_from_slice(&doc_count.to_le_bytes());
}

#[inline(always)]
fn fx_hash_bytes(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517cc1b727220a95;
    let mut h = 0u64;
    let mut i = 0usize;
    while i + 8 <= bytes.len() {
        let w = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap());
        h = (h.rotate_left(5) ^ w).wrapping_mul(K);
        i += 8;
    }
    while i < bytes.len() {
        h = (h.rotate_left(5) ^ (bytes[i] as u64)).wrapping_mul(K);
        i += 1;
    }
    h
}

/// Ultra-low-RAM, high-speed streaming FTS inverted index builder:
/// - Interns all unique terms into ONE flat `term_arena: Vec<u8>` with a custom open-addressing
///   table (ZERO per-term `String` allocations!).
/// - Packs all flushed 256-doc buckets into ONE flat `finished_arena: Vec<u8>` (ZERO per-bucket `Vec`!).
/// - Streams into `tree.insert_batch` in bounded 4,096-entry chunks using a reusable key buffer.
pub struct FtsStreamBuilder {
    term_arena: Vec<u8>,
    /// `(offset, len)` into `term_arena` for each `tid`
    term_spans: Vec<(u32, u16)>,
    /// Open-addressing hash table storing `tid` (`u32::MAX` = empty slot)
    term_table: Vec<u32>,
    term_bufs: Vec<StreamTermBuf>,
    /// Flat arena holding all completed 256-doc posting buckets
    finished_arena: Vec<u8>,
    /// Linked list nodes `(bucket_hi, arena_off, arena_len, prev_node_idx)` per finished bucket
    finished_nodes: Vec<(u64, u32, u32, u32)>,
    tok_buf: String,
    doc_toks: Vec<(u32, u32)>,
    added_docs: u64,
    added_tokens: u64,
}

struct StreamTermBuf {
    cur_bucket_hi: u64,
    doc_count: u32,
    prev_u: u64,
    /// Head index into `finished_nodes` (`u32::MAX` = none), in reverse chronological order
    fin_tail: u32,
    buf: Vec<u8>,
}

impl FtsStreamBuilder {
    pub fn new() -> Self {
        Self {
            term_arena: Vec::with_capacity(64 * 1024),
            term_spans: Vec::with_capacity(4096),
            term_table: vec![u32::MAX; 8192],
            term_bufs: Vec::with_capacity(4096),
            finished_arena: Vec::with_capacity(256 * 1024),
            finished_nodes: Vec::with_capacity(4096),
            tok_buf: String::with_capacity(64),
            doc_toks: Vec::with_capacity(64),
            added_docs: 0,
            added_tokens: 0,
        }
    }

    #[inline]
    fn intern_term(
        term_arena: &mut Vec<u8>,
        term_spans: &mut Vec<(u32, u16)>,
        term_table: &mut Vec<u32>,
        term_bufs: &mut Vec<StreamTermBuf>,
        t: &str,
        bucket_hi: u64,
    ) -> u32 {
        let tb = t.as_bytes();
        // Grow table at > 60% load factor
        if (term_spans.len() + 1) * 5 >= term_table.len() * 3 {
            let new_cap = (term_table.len() * 2).max(8192);
            let new_mask = new_cap - 1;
            let mut new_tbl = vec![u32::MAX; new_cap];
            for (tid, &(off, len)) in term_spans.iter().enumerate() {
                let s = &term_arena[off as usize..off as usize + len as usize];
                let mut slot = (fx_hash_bytes(s) as usize) & new_mask;
                while new_tbl[slot] != u32::MAX {
                    slot = (slot + 1) & new_mask;
                }
                new_tbl[slot] = tid as u32;
            }
            *term_table = new_tbl;
        }
        let mask = term_table.len() - 1;
        let mut slot = (fx_hash_bytes(tb) as usize) & mask;
        loop {
            let cur = term_table[slot];
            if cur == u32::MAX {
                let id = term_spans.len() as u32;
                let off = term_arena.len() as u32;
                let len = tb.len().min(u16::MAX as usize) as u16;
                term_arena.extend_from_slice(&tb[..len as usize]);
                term_spans.push((off, len));
                term_table[slot] = id;
                let mut buf = Vec::with_capacity(12);
                buf.extend_from_slice(&0u32.to_le_bytes()); // doc_count placeholder
                term_bufs.push(StreamTermBuf {
                    cur_bucket_hi: bucket_hi,
                    doc_count: 0,
                    prev_u: 0,
                    fin_tail: u32::MAX,
                    buf,
                });
                return id;
            }
            let (off, len) = term_spans[cur as usize];
            if &term_arena[off as usize..off as usize + len as usize] == tb {
                return cur;
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Streams one document in strictly ascending `pk` order with ZERO `String` cloning of `text`,
    /// splitting automatically into 256-doc buckets (`cur_u >> 8`) so live mutations later stay O(1)!
    pub fn add_doc_sorted(&mut self, pk: i64, text: &str) {
        self.doc_toks.clear();
        let term_arena = &mut self.term_arena;
        let term_spans = &mut self.term_spans;
        let term_table = &mut self.term_table;
        let term_bufs = &mut self.term_bufs;
        let doc_toks = &mut self.doc_toks;
        let cur_u = pk_to_ordered_u64(pk);
        let bucket_hi = cur_u >> FTS_BUCKET_SHIFT;

        let doc_len = for_each_token(text, &mut self.tok_buf, |t, pos| {
            let tid = Self::intern_term(term_arena, term_spans, term_table, term_bufs, t, bucket_hi);
            doc_toks.push((tid, pos));
        });

        self.added_docs += 1;
        self.added_tokens += doc_len as u64;
        if doc_toks.is_empty() {
            return;
        }
        let dl = doc_len.max(1) as u64;

        if doc_toks.len() > 1 {
            doc_toks.sort_unstable();
        }

        let n = doc_toks.len();
        let mut i = 0usize;
        while i < n {
            let tid = doc_toks[i].0;
            let mut j = i + 1;
            while j < n && doc_toks[j].0 == tid {
                j += 1;
            }
            let tf = (j - i) as u64;
            let entry = &mut term_bufs[tid as usize];
            if entry.doc_count > 0 && entry.cur_bucket_hi != bucket_hi {
                entry.buf[0..4].copy_from_slice(&entry.doc_count.to_le_bytes());
                let f_off = self.finished_arena.len() as u32;
                let f_len = entry.buf.len() as u32;
                self.finished_arena.extend_from_slice(&entry.buf);
                let node_idx = self.finished_nodes.len() as u32;
                self.finished_nodes
                    .push((entry.cur_bucket_hi, f_off, f_len, entry.fin_tail));
                entry.fin_tail = node_idx;
                entry.buf.clear();
                entry.buf.extend_from_slice(&0u32.to_le_bytes());
                entry.cur_bucket_hi = bucket_hi;
                entry.doc_count = 0;
                entry.prev_u = 0;
            } else if entry.doc_count == 0 {
                entry.cur_bucket_hi = bucket_hi;
            }
            encode_varint_u64(cur_u.wrapping_sub(entry.prev_u), &mut entry.buf);
            entry.prev_u = cur_u;
            encode_varint_u64(dl, &mut entry.buf);
            encode_varint_u64(tf, &mut entry.buf);
            let mut prev_p = 0u32;
            for k in i..j {
                let p = doc_toks[k].1;
                encode_varint_u64((p - prev_p) as u64, &mut entry.buf);
                prev_p = p;
            }
            entry.doc_count += 1;
            i = j;
        }
    }

    /// Finalizes and bulk-inserts all 256-doc bucketed posting lists into a fresh empty FTS `tree`
    /// in lexicographical `(term, bucket_hi)` order using bounded 4,096-entry chunks (zero giant Vec copies!).
    pub fn finish_fresh(mut self, tree: &BTree, lsn: Lsn) -> Result<()> {
        if self.added_docs == 0 {
            return Ok(());
        }
        // Release hash table immediately before B+Tree insertion!
        self.term_table = Vec::new();

        let mut order: Vec<u32> = (0..self.term_spans.len() as u32).collect();
        let arena = &self.term_arena;
        let spans = &self.term_spans;
        order.sort_unstable_by(|&a, &b| {
            let (ao, al) = spans[a as usize];
            let (bo, bl) = spans[b as usize];
            arena[ao as usize..ao as usize + al as usize]
                .cmp(&arena[bo as usize..bo as usize + bl as usize])
        });

        const CHUNK_ENTRIES: usize = 4096;
        let mut key_arena: Vec<u8> = Vec::with_capacity(64 * 1024);
        let mut val_arena: Vec<u8> = Vec::with_capacity(128 * 1024);
        let mut chunk_spans: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(CHUNK_ENTRIES);
        let mut chain: Vec<(u64, u32, u32)> = Vec::with_capacity(32);

        let flush_chunk = |ka: &mut Vec<u8>,
                           va: &mut Vec<u8>,
                           cs: &mut Vec<(u32, u32, u32, u32)>|
         -> Result<()> {
            if cs.is_empty() {
                return Ok(());
            }
            tree.insert_batch(
                cs.iter().map(|&(ks, ke, vs, ve)| {
                    (&ka[ks as usize..ke as usize], &va[vs as usize..ve as usize])
                }),
                lsn,
                true,
            )?;
            cs.clear();
            ka.clear();
            va.clear();
            Ok(())
        };

        for &id in &order {
            let (to, tl) = self.term_spans[id as usize];
            let tb = &self.term_arena[to as usize..to as usize + tl as usize];
            let st = &mut self.term_bufs[id as usize];

            // Walk finished bucket chain and reverse into ascending `bucket_hi` order
            chain.clear();
            let mut cur = st.fin_tail;
            while cur != u32::MAX {
                let (bhi, f_off, f_len, prev) = self.finished_nodes[cur as usize];
                chain.push((bhi, f_off, f_len));
                cur = prev;
            }
            for &(bhi, f_off, f_len) in chain.iter().rev() {
                let ks = key_arena.len() as u32;
                key_arena.push(FTS_POSTING_PREFIX);
                key_arena.extend_from_slice(tb);
                key_arena.push(0x00);
                key_arena.extend_from_slice(&bhi.to_be_bytes());
                let ke = key_arena.len() as u32;

                let vs = val_arena.len() as u32;
                val_arena.extend_from_slice(
                    &self.finished_arena[f_off as usize..f_off as usize + f_len as usize],
                );
                let ve = val_arena.len() as u32;
                chunk_spans.push((ks, ke, vs, ve));
                if chunk_spans.len() >= CHUNK_ENTRIES {
                    flush_chunk(&mut key_arena, &mut val_arena, &mut chunk_spans)?;
                }
            }

            if st.doc_count > 0 {
                st.buf[0..4].copy_from_slice(&st.doc_count.to_le_bytes());
                let ks = key_arena.len() as u32;
                key_arena.push(FTS_POSTING_PREFIX);
                key_arena.extend_from_slice(tb);
                key_arena.push(0x00);
                key_arena.extend_from_slice(&st.cur_bucket_hi.to_be_bytes());
                let ke = key_arena.len() as u32;

                let vs = val_arena.len() as u32;
                val_arena.extend_from_slice(&st.buf);
                let ve = val_arena.len() as u32;
                // Release per-term buffer immediately while streaming!
                st.buf = Vec::new();
                chunk_spans.push((ks, ke, vs, ve));
                if chunk_spans.len() >= CHUNK_ENTRIES {
                    flush_chunk(&mut key_arena, &mut val_arena, &mut chunk_spans)?;
                }
            }
        }
        flush_chunk(&mut key_arena, &mut val_arena, &mut chunk_spans)?;
        write_corpus_stats(tree, self.added_docs, self.added_tokens, lsn)?;
        Ok(())
    }
}

/// High-speed bulk FTS inverted index builder:
/// - Streams on-the-fly varint encoding when building a fresh index (8x lower peak RAM!)
/// - Merges seamlessly when appending into an existing populated FTS index.
pub fn fts_index_batch<'a, I>(tree: &BTree, docs: I, lsn: Lsn) -> Result<()>
where
    I: IntoIterator<Item = (&'a [u8; 8], &'a str)>,
{
    let mut sorted_docs: Vec<(i64, &'a str)> = docs
        .into_iter()
        .map(|(pk_be, text)| (dovetail_storage::decode_i64_key(pk_be), text))
        .collect();
    if sorted_docs.is_empty() {
        return Ok(());
    }
    sorted_docs.sort_unstable_by_key(|&(pk, _)| pk);

    let (old_docs, old_toks) = read_corpus_stats(tree)?;
    if old_docs == 0 {
        let mut builder = FtsStreamBuilder::new();
        for (pk, text) in sorted_docs {
            builder.add_doc_sorted(pk, text);
        }
        return builder.finish_fresh(tree, lsn);
    }

    let mut inverted: FxHashMap<String, Vec<(i64, u32, u32)>> =
        FxHashMap::with_capacity_and_hasher(4096, Default::default());
    let mut tok_buf = String::with_capacity(64);
    let mut added_docs = 0u64;
    let mut added_tokens = 0u64;

    #[inline]
    fn count_tokens_fast(text: &str) -> u32 {
        let mut cnt = 0u32;
        let mut in_tok = false;
        if text.is_ascii() {
            for &b in text.as_bytes() {
                if b.is_ascii_alphanumeric() {
                    if !in_tok {
                        cnt += 1;
                        in_tok = true;
                    }
                } else {
                    in_tok = false;
                }
            }
        } else {
            for ch in text.chars() {
                if ch.is_alphanumeric() {
                    if !in_tok {
                        cnt += 1;
                        in_tok = true;
                    }
                } else {
                    in_tok = false;
                }
            }
        }
        cnt
    }

    for (pk, text) in sorted_docs {
        added_docs += 1;
        let doc_len = count_tokens_fast(text);
        let dl = doc_len.max(1);
        added_tokens += doc_len as u64;

        for_each_token(text, &mut tok_buf, |t, pos| {
            if let Some(list) = inverted.get_mut(t) {
                list.push((pk, dl, pos));
            } else {
                inverted.insert(t.to_owned(), vec![(pk, dl, pos)]);
            }
        });
    }

    let mut term_keys: Vec<(Vec<u8>, Vec<(i64, u32, u32)>)> = Vec::with_capacity(inverted.len());
    for (t, list) in inverted {
        let mut i = 0usize;
        while i < list.len() {
            let bhi = pk_to_ordered_u64(list[i].0) >> FTS_BUCKET_SHIFT;
            let mut j = i + 1;
            while j < list.len() && (pk_to_ordered_u64(list[j].0) >> FTS_BUCKET_SHIFT) == bhi {
                j += 1;
            }
            term_keys.push((encode_term_bucket_key(&t, bhi), list[i..j].to_vec()));
            i = j;
        }
    }
    term_keys.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut val_arena: Vec<u8> = Vec::with_capacity(term_keys.len() * 16);
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(term_keys.len());

    for (key, flat) in &term_keys {
        let v_start = val_arena.len();
        if let Some(existing_bytes) = tree.get(key)? {
            let mut merged = decode_posting_list(&existing_bytes);
            let mut i = 0usize;
            while i < flat.len() {
                let pk = flat[i].0;
                let dl = flat[i].1;
                let mut j = i + 1;
                while j < flat.len() && flat[j].0 == pk {
                    j += 1;
                }
                let positions: Vec<u32> = flat[i..j].iter().map(|x| x.2).collect();
                let p = Posting {
                    pk,
                    doc_len: dl,
                    positions,
                };
                match merged.binary_search_by_key(&pk, |x| x.pk) {
                    Ok(idx) => merged[idx] = p,
                    Err(idx) => merged.insert(idx, p),
                }
                i = j;
            }
            let mut tmp = Vec::new();
            encode_posting_list(&merged, &mut tmp);
            val_arena.extend_from_slice(&tmp);
            spans.push((v_start, val_arena.len()));
            continue;
        }
        encode_flat_postings(flat, &mut val_arena);
        spans.push((v_start, val_arena.len()));
    }

    tree.insert_batch(
        term_keys
            .iter()
            .zip(spans.iter())
            .map(|((k, _), &(s, e))| (k.as_slice(), &val_arena[s..e])),
        lsn,
        true,
    )?;

    write_corpus_stats(tree, old_docs + added_docs, old_toks + added_tokens, lsn)?;
    Ok(())
}

/// Reads all 256-doc posting buckets for `term` in ascending PK order and scores with true corpus Okapi BM25.
fn scan_exact_term(tree: &BTree, term: &str, total_docs: f64, avgdl: f64) -> Result<Vec<(i64, f64)>> {
    let prefix = encode_term_exact_prefix(term);
    let end = prefix_upper_bound(&prefix);
    let mut buckets: Vec<Vec<u8>> = Vec::new();
    let mut total_df: u64 = 0;
    tree.scan_range(Some(&prefix), end.as_deref(), |k, v| {
        if k.len() == prefix.len() + 8 && k.starts_with(&prefix) {
            let c = posting_bucket_count(v);
            if c > 0 {
                total_df += c as u64;
                buckets.push(v.to_vec());
            }
        }
        true
    })?;
    if total_df == 0 {
        return Ok(Vec::new());
    }
    let df = total_df as f64;
    let idf = (1.0 + (total_docs - df + 0.5).max(0.0) / (df + 0.5))
        .ln()
        .max(0.01);
    let mut out = Vec::with_capacity(total_df as usize);
    for b in &buckets {
        decode_and_score_posting_list_with_idf(b, idf, avgdl, &mut out);
    }
    Ok(out)
}

fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    for b in end.iter_mut().rev() {
        if *b < 0xFF {
            *b += 1;
            return Some(end);
        }
    }
    None
}

/// Scans ALL unique terms starting with `prefix*` across their 256-doc posting buckets in a single B+Tree range scan!
fn scan_prefix_term(
    tree: &BTree,
    prefix: &str,
    total_docs: f64,
    avgdl: f64,
) -> Result<Vec<(i64, f64)>> {
    let start = encode_term_prefix(prefix);
    let end = prefix_upper_bound(&start);

    let mut matched_lists: Vec<Vec<(i64, f64)>> = Vec::new();
    let mut cur_term: Vec<u8> = Vec::new();
    let mut cur_buckets: Vec<Vec<u8>> = Vec::new();
    let mut cur_df: u64 = 0;

    let flush_term = |buckets: &mut Vec<Vec<u8>>, df_u: &mut u64, out_lists: &mut Vec<Vec<(i64, f64)>>| {
        if *df_u == 0 {
            buckets.clear();
            return;
        }
        let df = *df_u as f64;
        let idf = (1.0 + (total_docs - df + 0.5).max(0.0) / (df + 0.5))
            .ln()
            .max(0.01);
        let mut list = Vec::with_capacity(*df_u as usize);
        for b in buckets.iter() {
            decode_and_score_posting_list_with_idf(b, idf, avgdl, &mut list);
        }
        if !list.is_empty() {
            out_lists.push(list);
        }
        buckets.clear();
        *df_u = 0;
    };

    tree.scan_range(Some(&start), end.as_deref(), |k, v| {
        if k.len() >= 10 && k.starts_with(&start) && k[k.len() - 9] == 0x00 {
            let tslice = &k[1..k.len() - 9];
            if tslice != cur_term.as_slice() {
                flush_term(&mut cur_buckets, &mut cur_df, &mut matched_lists);
                cur_term.clear();
                cur_term.extend_from_slice(tslice);
            }
            let c = posting_bucket_count(v);
            if c > 0 {
                cur_df += c as u64;
                cur_buckets.push(v.to_vec());
            }
        }
        true
    })?;
    flush_term(&mut cur_buckets, &mut cur_df, &mut matched_lists);

    if matched_lists.is_empty() {
        return Ok(Vec::new());
    }
    if matched_lists.len() == 1 {
        return Ok(matched_lists.into_iter().next().unwrap());
    }
    let mut acc = matched_lists.remove(0);
    for next in matched_lists {
        acc = union_sorted(&acc, &next);
    }
    Ok(acc)
}

struct FlatPostings {
    /// `(pk, doc_len, pos_start, pos_len)`
    docs: Vec<(i64, u32, u32, u32)>,
    positions: Vec<u32>,
}

fn append_flat_postings(bytes: &[u8], out: &mut FlatPostings) {
    if bytes.len() < 4 {
        return;
    }
    let count = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
    out.docs.reserve(count);
    out.positions.reserve(count);
    let mut pos = 4usize;
    let mut prev_u = 0u64;

    for _ in 0..count {
        if pos >= bytes.len() {
            break;
        }
        let delta_u = decode_varint_u64(bytes, &mut pos);
        let cur_u = prev_u.wrapping_add(delta_u);
        prev_u = cur_u;
        let pk = ordered_u64_to_pk(cur_u);
        let doc_len = decode_varint_u64(bytes, &mut pos) as u32;
        let tf = decode_varint_u64(bytes, &mut pos) as usize;
        let p_start = out.positions.len() as u32;
        let mut prev_p = 0u32;
        for _ in 0..tf {
            let dp = decode_varint_u64(bytes, &mut pos) as u32;
            prev_p = prev_p.wrapping_add(dp);
            out.positions.push(prev_p);
        }
        out.docs.push((pk, doc_len, p_start, tf as u32));
    }
}

/// Exact in-index positional phrase matching (`"w0 w1 ... wk"`) with ZERO per-posting heap allocations
/// and ZERO base-table document reads!
fn scan_phrase_in_index(
    tree: &BTree,
    words: &[String],
    total_docs: f64,
    avgdl: f64,
) -> Result<Vec<(i64, f64)>> {
    if words.is_empty() {
        return Ok(Vec::new());
    }
    if words.len() == 1 {
        return scan_exact_term(tree, &words[0], total_docs, avgdl);
    }

    let mut word_lists: Vec<FlatPostings> = Vec::with_capacity(words.len());
    for w in words {
        let prefix = encode_term_exact_prefix(w);
        let end = prefix_upper_bound(&prefix);
        let mut flat = FlatPostings {
            docs: Vec::new(),
            positions: Vec::new(),
        };
        tree.scan_range(Some(&prefix), end.as_deref(), |k, v| {
            if k.len() == prefix.len() + 8 && k.starts_with(&prefix) {
                append_flat_postings(v, &mut flat);
            }
            true
        })?;
        if flat.docs.is_empty() {
            return Ok(Vec::new());
        }
        word_lists.push(flat);
    }

    // Ultra-fast zero-allocation 2-word phrase path (`"group commit"`):
    if word_lists.len() == 2 {
        let a = &word_lists[0];
        let b = &word_lists[1];
        let mut hits: Vec<(i64, u32, u32)> = Vec::with_capacity(a.docs.len().min(b.docs.len()));
        let (mut i, mut j) = (0usize, 0usize);
        while i < a.docs.len() && j < b.docs.len() {
            let (pk_a, dl_a, ps_a, pl_a) = a.docs[i];
            let (pk_b, _, ps_b, pl_b) = b.docs[j];
            match pk_a.cmp(&pk_b) {
                Ordering::Less => i += 1,
                Ordering::Greater => j += 1,
                Ordering::Equal => {
                    let pa = &a.positions[ps_a as usize..(ps_a + pl_a) as usize];
                    let pb = &b.positions[ps_b as usize..(ps_b + pl_b) as usize];
                    // Two-pointer adjacent position check: pb[y] == pa[x] + 1
                    let (mut x, mut y, mut cnt) = (0usize, 0usize, 0u32);
                    while x < pa.len() && y < pb.len() {
                        let target = pa[x].wrapping_add(1);
                        match pb[y].cmp(&target) {
                            Ordering::Less => y += 1,
                            Ordering::Greater => x += 1,
                            Ordering::Equal => {
                                cnt += 1;
                                x += 1;
                                y += 1;
                            }
                        }
                    }
                    if cnt > 0 {
                        hits.push((pk_a, dl_a, cnt));
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        if hits.is_empty() {
            return Ok(Vec::new());
        }
        let df = hits.len() as f64;
        let idf = (1.0 + (total_docs - df + 0.5).max(0.0) / (df + 0.5))
            .ln()
            .max(0.01);
        return Ok(hits
            .into_iter()
            .map(|(pk, dl, cnt)| {
                let tff = cnt as f64;
                let norm = tff * (BM25_K1 + 1.0)
                    / (tff + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl as f64 / avgdl)));
                (pk, idf * norm)
            })
            .collect());
    }

    // General N-word phrase path using flat position arena (zero per-doc Vec allocations!)
    let mut cand_docs: Vec<(i64, u32, u32, u32)> = word_lists[0].docs.clone();
    let mut cand_pos: Vec<u32> = word_lists[0].positions.clone();

    for (offset, next_flat) in word_lists.iter().enumerate().skip(1) {
        let step = offset as u32;
        let mut next_docs = Vec::with_capacity(cand_docs.len().min(next_flat.docs.len()));
        let mut next_pos = Vec::with_capacity(cand_pos.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < cand_docs.len() && j < next_flat.docs.len() {
            let (pk_a, dl_a, ps_a, pl_a) = cand_docs[i];
            let (pk_b, _, ps_b, pl_b) = next_flat.docs[j];
            match pk_a.cmp(&pk_b) {
                Ordering::Less => i += 1,
                Ordering::Greater => j += 1,
                Ordering::Equal => {
                    let pa = &cand_pos[ps_a as usize..(ps_a + pl_a) as usize];
                    let pb = &next_flat.positions[ps_b as usize..(ps_b + pl_b) as usize];
                    let new_ps = next_pos.len() as u32;
                    let (mut x, mut y) = (0usize, 0usize);
                    while x < pa.len() && y < pb.len() {
                        let target = pa[x].wrapping_add(step);
                        match pb[y].cmp(&target) {
                            Ordering::Less => y += 1,
                            Ordering::Greater => x += 1,
                            Ordering::Equal => {
                                next_pos.push(pa[x]);
                                x += 1;
                                y += 1;
                            }
                        }
                    }
                    let new_pl = (next_pos.len() as u32) - new_ps;
                    if new_pl > 0 {
                        next_docs.push((pk_a, dl_a, new_ps, new_pl));
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        cand_docs = next_docs;
        cand_pos = next_pos;
        if cand_docs.is_empty() {
            return Ok(Vec::new());
        }
    }

    let df = cand_docs.len() as f64;
    let idf = (1.0 + (total_docs - df + 0.5).max(0.0) / (df + 0.5))
        .ln()
        .max(0.01);
    let scored = cand_docs
        .into_iter()
        .map(|(pk, dl, _, pl)| {
            let tff = pl as f64;
            let norm = tff * (BM25_K1 + 1.0)
                / (tff + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl as f64 / avgdl)));
            (pk, idf * norm)
        })
        .collect();
    Ok(scored)
}

fn intersect_sorted(a: &[(i64, f64)], b: &[(i64, f64)]) -> Vec<(i64, f64)> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                out.push((a[i].0, a[i].1 + b[j].1));
                i += 1;
                j += 1;
            }
        }
    }
    out
}

fn union_sorted(a: &[(i64, f64)], b: &[(i64, f64)]) -> Vec<(i64, f64)> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            Ordering::Equal => {
                out.push((a[i].0, a[i].1 + b[j].1));
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

fn difference_sorted(a: &[(i64, f64)], excluded: &[(i64, f64)]) -> Vec<(i64, f64)> {
    let mut out = Vec::with_capacity(a.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < excluded.len() {
        match a[i].0.cmp(&excluded[j].0) {
            Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out
}

fn eval_node_on_index(
    tree: &BTree,
    node: &FtsNode,
    total_docs: f64,
    avgdl: f64,
) -> Result<Vec<(i64, f64)>> {
    match node {
        FtsNode::Term(t) => scan_exact_term(tree, t, total_docs, avgdl),
        FtsNode::Prefix(p) => scan_prefix_term(tree, p, total_docs, avgdl),
        FtsNode::Phrase(words) => scan_phrase_in_index(tree, words, total_docs, avgdl),
        FtsNode::And(parts) => {
            let mut positives = Vec::new();
            let mut negatives = Vec::new();
            for p in parts {
                if let FtsNode::Not(inner) = p {
                    negatives.push(inner.as_ref());
                } else {
                    positives.push(p);
                }
            }
            if positives.is_empty() {
                return Ok(Vec::new());
            }
            let mut lists = Vec::with_capacity(positives.len());
            for p in positives {
                let l = eval_node_on_index(tree, p, total_docs, avgdl)?;
                if l.is_empty() {
                    return Ok(Vec::new());
                }
                lists.push(l);
            }
            lists.sort_by_key(|l| l.len());
            let mut acc = lists.remove(0);
            for l in lists {
                acc = intersect_sorted(&acc, &l);
                if acc.is_empty() {
                    return Ok(Vec::new());
                }
            }
            for neg in negatives {
                let ex = eval_node_on_index(tree, neg, total_docs, avgdl)?;
                acc = difference_sorted(&acc, &ex);
                if acc.is_empty() {
                    return Ok(Vec::new());
                }
            }
            Ok(acc)
        }
        FtsNode::Or(parts) => {
            let mut acc = Vec::new();
            for p in parts {
                if matches!(p, FtsNode::Not(_)) {
                    continue;
                }
                let next = eval_node_on_index(tree, p, total_docs, avgdl)?;
                acc = union_sorted(&acc, &next);
            }
            Ok(acc)
        }
        FtsNode::Not(_) => Ok(Vec::new()),
    }
}

/// Executes an FTS query directly on the packed positional inverted B+Tree index!
/// Returns exact `(pk, corpus_bm25_score)` pairs sorted by `pk`, plus `false` (phrases are
/// already verified 100% accurately from in-index positions — ZERO base-table rechecks needed!).
pub fn fts_query_index(tree: &BTree, query_str: &str) -> Result<(Vec<(i64, f64)>, bool)> {
    let q = FtsQuery::parse(query_str);
    let Some(ref root) = q.root else {
        return Ok((Vec::new(), false));
    };
    let (docs, toks) = read_corpus_stats(tree)?;
    let total_docs = docs.max(1) as f64;
    let avgdl = if docs > 0 && toks > 0 {
        (toks as f64) / (docs as f64)
    } else {
        32.0
    };
    let hits = eval_node_on_index(tree, root, total_docs, avgdl)?;
    Ok((hits, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turkish_tokenizer_query_dsl_bm25_and_snippet() {
        let doc = "İstanbul'da Rust ile geliştirilen DovetailDB, Group Commit WAL ve MVCC sunar!";
        let toks = tokenize_fts(doc);
        assert!(toks.contains(&"istanbul".to_string()));
        assert!(toks.contains(&"geliştirilen".to_string()));
        assert!(toks.contains(&"dovetaildb".to_string()));

        assert!(fts_match_doc(doc, "istanbul rust"));
        assert!(fts_match_doc(doc, "dove* & wal"));
        assert!(fts_match_doc(doc, "\"group commit\""));
        assert!(!fts_match_doc(doc, "\"commit group\""));
        assert!(fts_match_doc(doc, "rust -java"));
        assert!(!fts_match_doc(doc, "rust -mvcc"));
        assert!(fts_match_doc(doc, "(python | rust) & wal"));

        assert!(fts_rank_doc(doc, "rust wal") > 0.0);
        let snip = fts_snippet_doc(doc, "dovetail* wal");
        assert!(snip.contains("<b>DovetailDB</b>"), "snippet was: {}", snip);
        assert!(snip.contains("<b>WAL</b>"), "snippet was: {}", snip);
    }
}
