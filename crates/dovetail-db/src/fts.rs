use std::cmp::Ordering;
use std::collections::HashMap;

use dovetail_common::{Lsn, Result};
use dovetail_storage::BTree;

use crate::exec::hash_join::FxHashMap;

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
/// Fast-paths pure ASCII text (byte loop) and seamlessly falls back to Unicode `chars()` for non-ASCII!
#[inline]
fn for_each_token<F>(text: &str, buf: &mut String, mut on_token: F) -> u32
where
    F: FnMut(&str, u32),
{
    let mut pos = 0u32;
    buf.clear();
    if text.is_ascii() {
        for &b in text.as_bytes() {
            if b.is_ascii_alphanumeric() {
                buf.push(b.to_ascii_lowercase() as char);
            } else if !buf.is_empty() {
                on_token(buf.as_str(), pos);
                pos = pos.saturating_add(1);
                buf.clear();
            }
        }
    } else {
        for ch in text.chars() {
            if ch.is_alphanumeric() {
                push_normalized_char(buf, ch);
            } else if !buf.is_empty() {
                on_token(buf.as_str(), pos);
                pos = pos.saturating_add(1);
                buf.clear();
            }
        }
    }
    if !buf.is_empty() {
        on_token(buf.as_str(), pos);
        pos = pos.saturating_add(1);
        buf.clear();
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

/// Ultra-fast zero-position-allocation decode for non-phrase BM25 scoring:
/// skips position varints in-place and produces `(pk, bm25_score)` directly!
fn decode_and_score_posting_list(buf: &[u8], total_docs: f64, avgdl: f64) -> Vec<(i64, f64)> {
    if buf.len() < 4 {
        return Vec::new();
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    if count == 0 {
        return Vec::new();
    }
    let df = count as f64;
    let idf = (1.0 + (total_docs - df + 0.5).max(0.0) / (df + 0.5))
        .ln()
        .max(0.01);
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
    out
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

#[inline]
fn encode_term_key(term: &str) -> Vec<u8> {
    let tb = term.as_bytes();
    let mut key = Vec::with_capacity(1 + tb.len());
    key.push(FTS_POSTING_PREFIX);
    key.extend_from_slice(tb);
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

/// Indexes a single document's terms + positions into the packed positional FTS B+Tree.
pub fn fts_index_document(tree: &BTree, pk_be: &[u8; 8], text: &str, lsn: Lsn) -> Result<()> {
    let pk = dovetail_storage::decode_i64_key(pk_be);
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
        let key = encode_term_key(&term);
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

/// Removes a document's stale postings from every term's packed posting list.
pub fn fts_unindex_document(tree: &BTree, pk_be: &[u8; 8], text: &str, lsn: Lsn) -> Result<()> {
    let pk = dovetail_storage::decode_i64_key(pk_be);
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut tok_buf = String::with_capacity(32);
    let doc_len = for_each_token(text, &mut tok_buf, |t, _| {
        if !seen.contains_key(t) {
            seen.insert(t.to_owned(), ());
        }
    });

    let mut enc_buf = Vec::new();
    for term in seen.keys() {
        let key = encode_term_key(term);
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

/// High-speed bulk FTS inverted index builder:
/// - Zero per-token `String` allocations via reusable token buffer + `FxHashMap`
/// - Zero per-posting `Vec<u32>` allocations via flat `(pk, doc_len, pos)` arrays
/// - Sorts terms lexicographically so B+Tree bulk insert hits the rightmost-append fast path!
pub fn fts_index_batch<'a, I>(tree: &BTree, docs: I, lsn: Lsn) -> Result<()>
where
    I: IntoIterator<Item = (&'a [u8; 8], &'a str)>,
{
    let mut inverted: FxHashMap<String, Vec<(i64, u32, u32)>> =
        FxHashMap::with_capacity_and_hasher(8192, Default::default());
    let mut tok_buf = String::with_capacity(64);
    let mut added_docs = 0u64;
    let mut added_tokens = 0u64;

    let mut sorted_docs: Vec<(i64, &'a str)> = docs
        .into_iter()
        .map(|(pk_be, text)| (dovetail_storage::decode_i64_key(pk_be), text))
        .collect();
    if sorted_docs.is_empty() {
        return Ok(());
    }
    sorted_docs.sort_unstable_by_key(|&(pk, _)| pk);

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
                let mut v = Vec::with_capacity(4);
                v.push((pk, dl, pos));
                inverted.insert(t.to_owned(), v);
            }
        });
    }

    let (old_docs, old_toks) = read_corpus_stats(tree)?;
    let has_existing = old_docs > 0;

    let mut term_keys: Vec<(Vec<u8>, Vec<(i64, u32, u32)>)> = inverted
        .into_iter()
        .map(|(t, list)| (encode_term_key(&t), list))
        .collect();
    term_keys.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut val_arena: Vec<u8> = Vec::with_capacity(term_keys.len() * 16);
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(term_keys.len());

    for (key, flat) in &term_keys {
        let v_start = val_arena.len();
        if has_existing {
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

/// Reads a single term's packed posting list and scores all docs with true corpus Okapi BM25.
fn scan_exact_term(tree: &BTree, term: &str, total_docs: f64, avgdl: f64) -> Result<Vec<(i64, f64)>> {
    let key = encode_term_key(term);
    let scored = tree
        .get_with(&key, |bytes| {
            decode_and_score_posting_list(bytes, total_docs, avgdl)
        })?
        .unwrap_or_default();
    Ok(scored)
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

/// Scans ALL unique terms starting with `prefix*` in a single compact B+Tree range scan!
fn scan_prefix_term(
    tree: &BTree,
    prefix: &str,
    total_docs: f64,
    avgdl: f64,
) -> Result<Vec<(i64, f64)>> {
    let start = encode_term_key(prefix);
    let end = prefix_upper_bound(&start);

    let mut matched_lists: Vec<Vec<(i64, f64)>> = Vec::new();
    tree.scan_range(Some(&start), end.as_deref(), |k, v| {
        if k.starts_with(&start) {
            let list = decode_and_score_posting_list(v, total_docs, avgdl);
            if !list.is_empty() {
                matched_lists.push(list);
            }
        }
        true
    })?;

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

/// Exact in-index positional phrase matching (`"w0 w1 ... wk"`) with ZERO base-table document reads!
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

    // Load packed positional lists for all words in the phrase
    let mut word_lists: Vec<Vec<Posting>> = Vec::with_capacity(words.len());
    for w in words {
        let key = encode_term_key(w);
        let list = tree
            .get_with(&key, decode_posting_list)?
            .unwrap_or_default();
        if list.is_empty() {
            return Ok(Vec::new());
        }
        word_lists.push(list);
    }

    // Two-pointer intersection across `word_lists[0]` and `word_lists[1..]` verifying exact `pos_k == pos_0 + k`!
    // Maintain current candidate `(pk, doc_len, valid_start_positions)`
    let mut candidates: Vec<(i64, u32, Vec<u32>)> = word_lists[0]
        .iter()
        .map(|p| (p.pk, p.doc_len, p.positions.clone()))
        .collect();

    for (offset, next_list) in word_lists.iter().enumerate().skip(1) {
        let step = offset as u32;
        let mut next_cands = Vec::with_capacity(candidates.len().min(next_list.len()));
        let (mut i, mut j) = (0usize, 0usize);
        while i < candidates.len() && j < next_list.len() {
            match candidates[i].0.cmp(&next_list[j].pk) {
                Ordering::Less => i += 1,
                Ordering::Greater => j += 1,
                Ordering::Equal => {
                    let next_pos = &next_list[j].positions;
                    let mut surviving = Vec::new();
                    for &start_p in &candidates[i].2 {
                        let target = start_p.wrapping_add(step);
                        if next_pos.binary_search(&target).is_ok() {
                            surviving.push(start_p);
                        }
                    }
                    if !surviving.is_empty() {
                        next_cands.push((candidates[i].0, candidates[i].1, surviving));
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        candidates = next_cands;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
    }

    let df = candidates.len() as f64;
    let idf = (1.0 + (total_docs - df + 0.5).max(0.0) / (df + 0.5))
        .ln()
        .max(0.01);
    let scored = candidates
        .into_iter()
        .map(|(pk, dl, hits)| {
            let tff = hits.len() as f64;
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
