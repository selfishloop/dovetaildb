//! `LIKE`, `SIMILAR TO` and regular expressions.

use std::cell::RefCell;
use std::rc::Rc;

use dovetail_common::{DovetailError, Result, Value};

use super::{Args, Def, SetDef};
use crate::array::Array;
use crate::regex::{cached, fold_char, Captures};
use crate::search::{fts_match_doc, fts_rank_doc, fts_snippet_doc};

/// A pattern of `LIKE`, read once for many rows.
#[derive(Debug)]
pub struct Like {
    parts: Vec<Part>,
    fold: bool,
    /// The text of patterns such as `abc%` and `%abc%`, where searching for it is enough.
    simple: Option<(bool, String, bool)>,
}

#[derive(Debug, PartialEq)]
enum Part {
    Char(char),
    One,
    Many,
}

impl Like {
    /// `escape` is an empty text if no character has that meaning.
    pub fn new(pattern: &str, escape: &str, fold: bool) -> Result<Like> {
        let mut marks = escape.chars();
        let escape = marks.next();
        if marks.next().is_some() {
            return Err(DovetailError::sql("22019", "invalid escape string"));
        }
        let mut parts = vec![];
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            parts.push(match c {
                c if Some(c) == escape => {
                    let next = chars.next().ok_or_else(|| {
                        DovetailError::sql("22025", "LIKE pattern must not end with escape character")
                    })?;
                    Part::Char(if fold { fold_char(next) } else { next })
                }
                '%' if parts.last() == Some(&Part::Many) => continue,
                '%' => Part::Many,
                '_' => Part::One,
                c => Part::Char(if fold { fold_char(c) } else { c }),
            });
        }
        let start = parts.first() == Some(&Part::Many);
        let end = parts.len() > 1 && parts.last() == Some(&Part::Many);
        let middle = &parts[start as usize..parts.len() - end as usize];
        let literal: Option<String> = middle.iter().map(|p| if let Part::Char(c) = p { Some(*c) } else { None }).collect();
        let simple = literal.filter(|_| !fold).map(|text| (start, text, end));
        Ok(Like { parts, fold, simple })
    }

    /// The text that all matches start with, if upper and lower case differ.
    pub fn prefix(&self) -> String {
        let chars = self.parts.iter().map_while(|p| if let Part::Char(c) = p { Some(*c) } else { None });
        if self.fold { String::new() } else { chars.collect() }
    }

    pub fn matches(&self, text: &str) -> bool {
        match &self.simple {
            Some((false, s, false)) => return text == s,
            Some((false, s, true)) => return text.starts_with(s),
            Some((true, s, false)) => return text.ends_with(s),
            Some((true, s, true)) => return text.contains(s),
            None => {}
        }
        let mut at = 0;
        let mut rest = text;
        // Where to continue if the text after the last `%` does not match.
        let mut retry: Option<(usize, &str)> = None;
        loop {
            let mut chars = rest.chars();
            let matched = match self.parts.get(at) {
                Some(Part::Many) => {
                    at += 1;
                    if at == self.parts.len() {
                        return true;
                    }
                    retry = Some((at, rest));
                    continue;
                }
                Some(Part::One) => chars.next().is_some(),
                Some(Part::Char(p)) => chars.next().is_some_and(|c| c == *p || (self.fold && fold_char(c) == *p)),
                None if rest.is_empty() => return true,
                None => false,
            };
            if matched {
                rest = chars.as_str();
                at += 1;
                continue;
            }
            let Some((part, from)) = retry else { return false };
            let mut from = from.chars();
            if from.next().is_none() {
                return false;
            }
            (at, rest) = (part, from.as_str());
            retry = Some((part, from.as_str()));
        }
    }
}

type LikeKey = (String, String, bool);

/// The pattern of the last call, which is usually the same for all rows.
pub fn cached_like(pattern: &str, escape: &str, fold: bool) -> Result<Rc<Like>> {
    thread_local! {
        static LAST: RefCell<Option<(LikeKey, Rc<Like>)>> = const { RefCell::new(None) };
    }
    LAST.with_borrow_mut(|last| match last {
        Some(((p, e, f), like)) if p == pattern && e == escape && *f == fold => Ok(like.clone()),
        _ => {
            let like = Rc::new(Like::new(pattern, escape, fold)?);
            *last = Some(((pattern.to_owned(), escape.to_owned(), fold), like.clone()));
            Ok(like)
        }
    })
}

fn like(a: &Args, fold: bool, negated: bool) -> Result<Value> {
    let escape = if a.len() > 2 { a.text(2)? } else { "\\" };
    Ok(Value::Bool(cached_like(a.text(1)?, escape, fold)?.matches(a.text(0)?) != negated))
}

fn regex(a: &Args, flags: &str, negated: bool) -> Result<Value> {
    let text: Vec<char> = a.text(0)?.chars().collect();
    Ok(Value::Bool(cached(a.text(1)?, flags)?.is_match(&text)? != negated))
}

/// Turns a pattern of `SIMILAR TO` into a regular expression.
fn similar_pattern(pattern: &str, escape: &str) -> Result<String> {
    let mut out = String::from("^(?:");
    let mut chars = pattern.chars();
    let mut in_brackets = false;
    while let Some(c) = chars.next() {
        if escape.starts_with(c) && !escape.is_empty() {
            let next = chars.next().ok_or_else(|| {
                DovetailError::sql("22025", "SIMILAR TO pattern must not end with escape character")
            })?;
            // `\"` separates the parts of `substring(x SIMILAR a ESCAPE b)`.
            if next == '"' {
                return Err(DovetailError::unsupported("escape-double-quote in SIMILAR TO"));
            }
            out.push('\\');
            out.push(next);
            continue;
        }
        match c {
            '[' => in_brackets = true,
            ']' => in_brackets = false,
            '%' if !in_brackets => {
                out.push_str(".*");
                continue;
            }
            '_' if !in_brackets => {
                out.push('.');
                continue;
            }
            '(' => {
                out.push_str("(?:");
                continue;
            }
            '.' | '^' | '$' | '\\' if !in_brackets => out.push('\\'),
            '\\' => out.push('\\'),
            _ => {}
        }
        out.push(c);
    }
    out.push_str(")$");
    Ok(out)
}

/// The flags without `g`, and whether that was among them.
fn split_flags(flags: &str) -> (String, bool) {
    (flags.replace('g', ""), flags.contains('g'))
}

fn no_global(flags: &str, function: &str) -> Result<()> {
    if flags.contains('g') {
        let message = format!("{function}() does not support the \"global\" option");
        return Err(DovetailError::sql("22023", message));
    }
    Ok(())
}

fn part(text: &[char], range: Option<(usize, usize)>) -> Value {
    range.map_or(Value::Null, |(start, end)| Value::Text(text[start..end].iter().collect()))
}

/// The groups of a match, or all of it if the expression has none.
fn groups(text: &[char], captures: &Captures) -> Value {
    let from = usize::from(captures.len() > 1);
    Array::from_items(captures[from..].iter().map(|c| part(text, *c)).collect()).into_value()
}

fn chars(a: &Args) -> Result<Vec<char>> {
    Ok(a.text(0)?.chars().collect())
}

/// Argument `i` as a number that must be at least `least`, or `default` if it is not given.
fn number(a: &Args, i: usize, default: i64, least: i64, name: &str) -> Result<usize> {
    let n = if i < a.len() { a.int(i)? } else { default };
    if n < least {
        return Err(DovetailError::sql("22023", format!("invalid value for parameter \"{name}\": {n}")));
    }
    Ok(n as usize)
}

fn flags<'a>(a: &Args<'a>, i: usize) -> Result<&'a str> {
    if i < a.len() { a.text(i) } else { Ok("") }
}

fn replace(a: &Args, start: usize, nth: usize, flag_text: &str) -> Result<Value> {
    let (flags, global) = split_flags(flag_text);
    let text = chars(a)?;
    let regex = cached(a.text(1)?, &flags)?;
    let new = a.text(2)?;
    let mut out = String::new();
    let mut copied = 0;
    let nth = if global { 0 } else { nth };
    let from = (start - 1).min(text.len());
    let matches = match nth {
        1 => regex.find(&text, from)?.into_iter().collect(),
        _ => regex.find_all(&text, from)?,
    };
    for (i, captures) in matches.iter().enumerate() {
        if nth > 0 && i + 1 != nth {
            continue;
        }
        let (start, end) = captures[0].unwrap_or_default();
        out.extend(&text[copied..start]);
        copied = end;
        let mut template = new.chars();
        while let Some(c) = template.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            let group = match template.next() {
                Some('&') => Some(0),
                Some(c @ '1'..='9') => Some(c as usize - '0' as usize),
                Some('\\') => {
                    out.push('\\');
                    None
                }
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                    None
                }
                None => {
                    out.push('\\');
                    None
                }
            };
            if let Some((start, end)) = group.and_then(|g| captures.get(g).copied().flatten()) {
                out.extend(&text[start..end]);
            }
        }
    }
    out.extend(&text[copied..]);
    Ok(Value::Text(out))
}

fn split(a: &Args) -> Result<Vec<Value>> {
    let options = flags(a, 2)?;
    no_global(options, "regexp_split_to_array")?;
    let text = chars(a)?;
    let mut parts = vec![];
    let mut copied = 0;
    for captures in cached(a.text(1)?, options)?.find_all(&text, 0)? {
        let (start, end) = captures[0].unwrap_or_default();
        // Empty matches at the ends separate nothing.
        if end == start && (start == copied || start >= text.len()) {
            continue;
        }
        parts.push(part(&text, Some((copied, start))));
        copied = end;
    }
    parts.push(part(&text, Some((copied, text.len()))));
    Ok(parts)
}

/// `regexp_instr` and `regexp_substr`: the match or group that the arguments choose.
fn nth_match(a: &Args, has_end_option: bool) -> Result<(Vec<char>, Option<(usize, usize)>)> {
    let shift = has_end_option as usize;
    let text = chars(a)?;
    let start = number(a, 2, 1, 1, "start")?;
    let nth = number(a, 3, 1, 1, "n")?;
    let options = flags(a, 4 + shift)?;
    no_global(options, if has_end_option { "regexp_instr" } else { "regexp_substr" })?;
    let group = number(a, 5 + shift, 0, 0, "subexpr")?;
    let matches = cached(a.text(1)?, options)?.find_all(&text, start - 1)?;
    let found = matches.get(nth - 1).and_then(|c| c.get(group).copied().flatten());
    Ok((text, found))
}

pub const FUNCTIONS: &[Def] = &[
    ("@@", "text,text", "bool", |a| Ok(Value::Bool(fts_match_doc(a.text(0)?, a.text(1)?)))),
    ("fts_match", "text,text", "bool", |a| Ok(Value::Bool(fts_match_doc(a.text(0)?, a.text(1)?)))),
    ("fts_rank", "text,text", "float8", |a| Ok(Value::Float64(fts_rank_doc(a.text(0)?, a.text(1)?)))),
    ("bm25", "text,text", "float8", |a| Ok(Value::Float64(fts_rank_doc(a.text(0)?, a.text(1)?)))),
    ("fts_snippet", "text,text", "text", |a| Ok(Value::Text(fts_snippet_doc(a.text(0)?, a.text(1)?)))),
    ("~~", "text,text;text,text,text", "bool", |a| like(a, false, false)),
    ("!~~", "text,text;text,text,text", "bool", |a| like(a, false, true)),
    ("~~*", "text,text;text,text,text", "bool", |a| like(a, true, false)),
    ("!~~*", "text,text;text,text,text", "bool", |a| like(a, true, true)),
    ("~", "text,text", "bool", |a| regex(a, "", false)),
    ("~*", "text,text", "bool", |a| regex(a, "i", false)),
    ("!~", "text,text", "bool", |a| regex(a, "", true)),
    ("!~*", "text,text", "bool", |a| regex(a, "i", true)),
    ("__similar_to", "text,text;text,text,text", "bool", |a| {
        let escape = if a.len() > 2 { a.text(2)? } else { "\\" };
        let text: Vec<char> = a.text(0)?.chars().collect();
        Ok(Value::Bool(cached(&similar_pattern(a.text(1)?, escape)?, "")?.is_match(&text)?))
    }),
    ("substring", "text,text", "text", |a| {
        let text = chars(a)?;
        let found = cached(a.text(1)?, "")?.find(&text, 0)?;
        Ok(found.map_or(Value::Null, |c| part(&text, c[usize::from(c.len() > 1)])))
    }),
    ("regexp_like", "text,text;text,text,text", "bool", |a| {
        no_global(flags(a, 2)?, "regexp_like")?;
        regex(a, flags(a, 2)?, false)
    }),
    ("regexp_match", "text,text;text,text,text", "text[]", |a| {
        no_global(flags(a, 2)?, "regexp_match")?;
        let text = chars(a)?;
        let found = cached(a.text(1)?, flags(a, 2)?)?.find(&text, 0)?;
        Ok(found.map_or(Value::Null, |c| groups(&text, &c)))
    }),
    ("regexp_replace", "text,text,text;text,text,text,text", "text", |a| replace(a, 1, 1, flags(a, 3)?)),
    ("regexp_replace", "text,text,text,int4;text,text,text,int4,int4;text,text,text,int4,int4,text", "text", |a| {
        let start = number(a, 3, 1, 1, "start")?;
        replace(a, start, number(a, 4, 1, 0, "n")?, flags(a, 5)?)
    }),
    ("regexp_split_to_array", "text,text;text,text,text", "text[]", |a| Ok(Array::from_items(split(a)?).into_value())),
    ("regexp_count", "text,text;text,text,int4;text,text,int4,text", "int4", |a| {
        let start = number(a, 2, 1, 1, "start")?;
        no_global(flags(a, 3)?, "regexp_count")?;
        Ok(Value::Int64(cached(a.text(1)?, flags(a, 3)?)?.find_all(&chars(a)?, start - 1)?.len() as i64))
    }),
    (
        "regexp_substr",
        "text,text;text,text,int4;text,text,int4,int4;text,text,int4,int4,text;text,text,int4,int4,text,int4",
        "text",
        |a| {
            let (text, found) = nth_match(a, false)?;
            Ok(part(&text, found))
        },
    ),
    (
        "regexp_instr",
        "text,text;text,text,int4;text,text,int4,int4;text,text,int4,int4,int4;text,text,int4,int4,int4,text;\
         text,text,int4,int4,int4,text,int4",
        "int4",
        |a| {
            let at_end = number(a, 4, 0, 0, "endoption")? > 0;
            let (_, found) = nth_match(a, true)?;
            Ok(Value::Int64(found.map_or(0, |(start, end)| 1 + if at_end { end } else { start }) as i64))
        },
    ),
];

pub const SETS: &[SetDef] = &[
    ("regexp_matches", "text,text;text,text,text", "regexp_matches text[]", |a, emit| {
        let (options, global) = split_flags(flags(a, 2)?);
        let text = chars(a)?;
        let regex = cached(a.text(1)?, &options)?;
        let found = if global { regex.find_all(&text, 0)? } else { regex.find(&text, 0)?.into_iter().collect() };
        for captures in found {
            if !emit(vec![groups(&text, &captures)])? {
                break;
            }
        }
        Ok(())
    }),
    ("regexp_split_to_table", "text,text;text,text,text", "regexp_split_to_table text", |a, emit| {
        for part in split(a)? {
            if !emit(vec![part])? {
                break;
            }
        }
        Ok(())
    }),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_patterns() {
        for (text, pattern, expected) in [
            ("abc", "a%", true),
            ("abc", "%b%", true),
            ("abc", "a_c", true),
            ("abc", "ab", false),
            ("", "%", true),
            ("", "_", false),
            ("%abc", "%c", true),
            ("50x", "50\\%", false),
            ("50%", "50\\%", true),
            ("a_b", "a\\_b", true),
            ("aXbXc", "%X%X_", true),
            ("aabab", "a%ab", true),
            ("şçö", "ş_ö", true),
            ("abc", "abc%%", true),
        ] {
            assert_eq!(Like::new(pattern, "\\", false).unwrap().matches(text), expected, "{text} LIKE {pattern}");
        }
        assert!(Like::new("ŞA%", "\\", true).unwrap().matches("şaX"));
        assert!(Like::new("istanbul", "\\", true).unwrap().matches("İstanbul"));
        assert!(!Like::new("ısparta", "\\", true).unwrap().matches("ISPARTA"));
        assert!(Like::new("a!%", "!", false).unwrap().matches("a%"));
        assert!(Like::new("a\\", "\\", false).is_err());
        assert!(Like::new("a\\", "", false).unwrap().matches("a\\"));
        assert_eq!(Like::new("ab\\_c%d", "\\", false).unwrap().prefix(), "ab_c");
    }
}
