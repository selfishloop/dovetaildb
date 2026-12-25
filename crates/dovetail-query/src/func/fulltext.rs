//! The functions and operators of `tsvector` and `tsquery`.

use dovetail_common::{DovetailError, Result, SqlType, Value};

use super::json::{doc, Doc};
use super::{Args, Def, SetDef};
use crate::array::Array;
use crate::fulltext::{headline, rank, rank_cover, weight, Config, TsQuery, TsVector};

fn vector(a: &Args, i: usize) -> Result<TsVector> {
    TsVector::parse(a.text(i)?)
}

fn query(a: &Args, i: usize) -> Result<TsQuery> {
    TsQuery::parse(a.text(i)?, None)
}

fn out(value: impl std::fmt::Display) -> Result<Value> {
    Ok(Value::Text(value.to_string()))
}

/// The configuration in front of `count` other arguments, or that of the session.
fn config(a: &Args, count: usize) -> Result<Config> {
    match a.len() > count {
        true => Config::of_oid(a.int(0)?),
        false => match a.env.system("get_current_ts_config", &[])? {
            Value::Int64(oid) => Config::of_oid(oid),
            _ => Ok(Config::English),
        },
    }
}

fn last(a: &Args) -> usize {
    a.len() - 1
}

/// Which parts of a JSON value are searched.
#[derive(Default, Clone, Copy)]
struct Parts {
    keys: bool,
    strings: bool,
    numbers: bool,
    booleans: bool,
}

fn parts(filter: Doc) -> Result<Parts> {
    let wrong = |message: &str| DovetailError::sql("22023", message);
    let items = match filter.kind() {
        "array" => filter.items(),
        "object" => return Err(wrong("wrong flag type, only arrays and scalars are allowed")),
        _ => vec![filter],
    };
    let mut out = Parts::default();
    for item in items {
        if item.kind() != "string" {
            return Err(wrong("flag array element is not a string"));
        }
        let Value::Text(name) = item.text()? else { continue };
        match name.to_ascii_lowercase().as_str() {
            "all" => out = Parts { keys: true, strings: true, numbers: true, booleans: true },
            "key" => out.keys = true,
            "string" => out.strings = true,
            "numeric" => out.numbers = true,
            "boolean" => out.booleans = true,
            _ => return Err(wrong(&format!("wrong flag in flag array: \"{name}\""))),
        }
    }
    Ok(out)
}

fn collect(doc: &Doc, parts: Parts, out: &mut Vec<String>) -> Result<()> {
    match doc.kind() {
        "array" => doc.items().iter().try_for_each(|item| collect(item, parts, out))?,
        "object" => {
            for (key, value) in doc.fields()? {
                if parts.keys {
                    out.push(key);
                }
                collect(&value, parts, out)?;
            }
        }
        kind => {
            let is_wanted = match kind {
                "string" => parts.strings,
                "number" => parts.numbers,
                "boolean" => parts.booleans,
                _ => false,
            };
            if let (true, Value::Text(text)) = (is_wanted, doc.text()?) {
                out.push(text);
            }
        }
    }
    Ok(())
}

fn of_json(config: Config, doc: Doc, parts: Parts) -> Result<Value> {
    let mut texts = vec![];
    collect(&doc, parts, &mut texts)?;
    out(TsVector::of_texts(config, texts.iter().map(String::as_str)))
}

fn found(vector: TsVector, query: TsQuery) -> Result<Value> {
    Ok(Value::Bool(query.matches(&vector)))
}

/// `ts_rank` and `ts_rank_cd`: `[weights,] vector, query [, method]`
fn ranked(a: &Args, rank: fn(&[f32; 4], &TsVector, &TsQuery, i64) -> f32) -> Result<Value> {
    let mut weights = [0.1f32, 0.2, 0.4, 1.0];
    let has_weights = a.types[0].item().is_some();
    if has_weights {
        let array = a.array(0)?;
        let wrong = |code, message: &str| Err(DovetailError::sql(code, message));
        if array.dims.len() != 1 {
            return wrong("2202E", "array of weight must be one-dimensional");
        }
        if array.items.len() < 4 {
            return wrong("2202E", "array of weight is too short");
        }
        if array.items.contains(&Value::Null) {
            return wrong("22004", "array of weight must not contain nulls");
        }
        for (own, given) in weights.iter_mut().zip(&array.items) {
            if let Value::Float64(n) = given {
                if *n > 1.0 {
                    return wrong("22023", "weight out of range");
                }
                *own = if *n >= 0.0 { *n as f32 } else { *own };
            }
        }
    }
    let at = has_weights as usize;
    let method = if a.len() > at + 2 { a.int(at + 2)? } else { 0 };
    Ok(Value::Float64(rank(&weights, &vector(a, at)?, &query(a, at + 1)?, method) as f64))
}

fn letter(text: &str) -> Result<u8> {
    weight(text.chars().next().unwrap_or('\0'))
}

fn deleted(a: &Args, words: Vec<String>) -> Result<Value> {
    let mut vector = vector(a, 0)?;
    vector.0.retain(|l| !words.contains(&l.text));
    out(vector)
}

/// If all words of the second query are in the first.
fn contains(all: &TsQuery, some: &TsQuery) -> Result<Value> {
    let all = all.operands();
    Ok(Value::Bool(some.operands().iter().all(|o| all.iter().any(|a| a.text == o.text))))
}

/// `ts_headline([config,] text, query [, options])`
fn marked(a: &Args) -> Result<Value> {
    let has_config = matches!(a.types[0], SqlType::RegConfig);
    let config = if has_config { Config::of_oid(a.int(0)?)? } else { config(a, a.len())? };
    let at = has_config as usize;
    let options = if a.len() > at + 2 { a.text(at + 2)? } else { "" };
    Ok(Value::Text(headline(config, a.text(at)?, &query(a, at + 1)?, options)?))
}

const STRINGS: Parts = Parts { keys: false, strings: true, numbers: false, booleans: false };

pub const FUNCTIONS: &[Def] = &[
    ("~get_current_ts_config", "", "regconfig", |a| a.env.system("get_current_ts_config", &[])),
    ("~to_tsvector", "text", "tsvector", |a| out(TsVector::of_text(config(a, 1)?, a.text(last(a))?))),
    ("to_tsvector", "regconfig,text", "tsvector", |a| out(TsVector::of_text(config(a, 1)?, a.text(last(a))?))),
    ("~to_tsvector", "json;jsonb", "tsvector", |a| of_json(config(a, 1)?, doc(a, last(a))?, STRINGS)),
    ("to_tsvector", "regconfig,json;regconfig,jsonb", "tsvector", |a| of_json(config(a, 1)?, doc(a, last(a))?, STRINGS)),
    ("~json_to_tsvector", "json,jsonb", "tsvector", |a| {
        of_json(config(a, 2)?, doc(a, last(a) - 1)?, parts(doc(a, last(a))?)?)
    }),
    ("json_to_tsvector", "regconfig,json,jsonb", "tsvector", |a| {
        of_json(config(a, 2)?, doc(a, last(a) - 1)?, parts(doc(a, last(a))?)?)
    }),
    ("~jsonb_to_tsvector", "jsonb,jsonb", "tsvector", |a| {
        of_json(config(a, 2)?, doc(a, last(a) - 1)?, parts(doc(a, last(a))?)?)
    }),
    ("jsonb_to_tsvector", "regconfig,jsonb,jsonb", "tsvector", |a| {
        of_json(config(a, 2)?, doc(a, last(a) - 1)?, parts(doc(a, last(a))?)?)
    }),
    ("~to_tsquery", "text", "tsquery", |a| out(TsQuery::parse(a.text(last(a))?, Some(config(a, 1)?))?)),
    ("to_tsquery", "regconfig,text", "tsquery", |a| out(TsQuery::parse(a.text(last(a))?, Some(config(a, 1)?))?)),
    ("~plainto_tsquery", "text", "tsquery", |a| out(TsQuery::plain(config(a, 1)?, a.text(last(a))?))),
    ("plainto_tsquery", "regconfig,text", "tsquery", |a| out(TsQuery::plain(config(a, 1)?, a.text(last(a))?))),
    ("~phraseto_tsquery", "text", "tsquery", |a| out(TsQuery::phrase(config(a, 1)?, a.text(last(a))?))),
    ("phraseto_tsquery", "regconfig,text", "tsquery", |a| out(TsQuery::phrase(config(a, 1)?, a.text(last(a))?))),
    ("~websearch_to_tsquery", "text", "tsquery", |a| out(TsQuery::web(config(a, 1)?, a.text(last(a))?)?)),
    ("websearch_to_tsquery", "regconfig,text", "tsquery", |a| out(TsQuery::web(config(a, 1)?, a.text(last(a))?)?)),
    ("@@", "tsvector,tsquery", "bool", |a| found(vector(a, 0)?, query(a, 1)?)),
    ("@@", "tsquery,tsvector", "bool", |a| found(vector(a, 1)?, query(a, 0)?)),
    ("~ @@", "text,tsquery", "bool", |a| found(TsVector::of_text(config(a, 2)?, a.text(0)?), query(a, 1)?)),
    ("~ @@", "text,text", "bool", |a| {
        let config = config(a, 2)?;
        found(TsVector::of_text(config, a.text(0)?), TsQuery::plain(config, a.text(1)?))
    }),
    ("ts_match_vq", "tsvector,tsquery", "bool", |a| found(vector(a, 0)?, query(a, 1)?)),
    ("ts_match_qv", "tsquery,tsvector", "bool", |a| found(vector(a, 1)?, query(a, 0)?)),
    ("||", "tsvector,tsvector", "tsvector", |a| out(vector(a, 0)?.concat(vector(a, 1)?))),
    ("tsvector_concat", "tsvector,tsvector", "tsvector", |a| out(vector(a, 0)?.concat(vector(a, 1)?))),
    ("||", "tsquery,tsquery", "tsquery", |a| out(query(a, 0)?.or(query(a, 1)?))),
    ("tsquery_or", "tsquery,tsquery", "tsquery", |a| out(query(a, 0)?.or(query(a, 1)?))),
    ("&&", "tsquery,tsquery", "tsquery", |a| out(query(a, 0)?.and(query(a, 1)?))),
    ("tsquery_and", "tsquery,tsquery", "tsquery", |a| out(query(a, 0)?.and(query(a, 1)?))),
    ("!!", "tsquery", "tsquery", |a| out(query(a, 0)?.not())),
    ("tsquery_not", "tsquery", "tsquery", |a| out(query(a, 0)?.not())),
    ("<->", "tsquery,tsquery", "tsquery", |a| out(query(a, 0)?.then(query(a, 1)?, 1))),
    ("tsquery_phrase", "tsquery,tsquery;tsquery,tsquery,int4", "tsquery", |a| {
        let distance = if a.len() > 2 { a.int(2)? } else { 1 };
        if !(0..=16384).contains(&distance) {
            let message = "distance in phrase operator must be an integer value between zero and 16384 inclusive";
            return Err(DovetailError::sql("22023", message));
        }
        out(query(a, 0)?.then(query(a, 1)?, distance as u16))
    }),
    ("@>", "tsquery,tsquery", "bool", |a| contains(&query(a, 0)?, &query(a, 1)?)),
    ("<@", "tsquery,tsquery", "bool", |a| contains(&query(a, 1)?, &query(a, 0)?)),
    ("numnode", "tsquery", "int4", |a| Ok(Value::Int64(query(a, 0)?.node_count() as i64))),
    ("querytree", "tsquery", "text", |a| Ok(Value::Text(query(a, 0)?.indexable()))),
    ("strip", "tsvector", "tsvector", |a| out(vector(a, 0)?.strip())),
    ("length", "tsvector", "int4", |a| Ok(Value::Int64(vector(a, 0)?.0.len() as i64))),
    ("setweight", "tsvector,\"char\"", "tsvector", |a| out(vector(a, 0)?.set_weight(letter(a.text(1)?)?, None))),
    ("setweight", "tsvector,\"char\",text[]", "tsvector", |a| {
        out(vector(a, 0)?.set_weight(letter(a.text(1)?)?, Some(&a.texts(2)?)))
    }),
    ("ts_filter", "tsvector,\"char\"[]", "tsvector", |a| {
        let mut weights = vec![];
        for item in a.array(1)?.items {
            match item {
                Value::Text(text) => weights.push(letter(&text)?),
                _ => return Err(DovetailError::sql("22004", "weight array may not contain nulls")),
            }
        }
        out(vector(a, 0)?.filter(&weights))
    }),
    ("ts_delete", "tsvector,text", "tsvector", |a| deleted(a, vec![a.text(1)?.to_owned()])),
    ("ts_delete", "tsvector,text[]", "tsvector", |a| deleted(a, a.texts(1)?)),
    ("array_to_tsvector", "text[]", "tsvector", |a| {
        for item in a.array(0)?.items {
            match item {
                Value::Null => return Err(DovetailError::sql("22004", "lexeme array may not contain nulls")),
                Value::Text(text) if text.is_empty() => {
                    return Err(DovetailError::sql("2200F", "lexeme array may not contain empty strings"));
                }
                _ => {}
            }
        }
        out(TsVector::of_words(a.texts(0)?))
    }),
    ("tsvector_to_array", "tsvector", "text[]", |a| {
        Ok(Array::from_items(vector(a, 0)?.0.into_iter().map(|l| Value::Text(l.text)).collect()).into_value())
    }),
    ("ts_rank", "tsvector,tsquery;tsvector,tsquery,int4;real[],tsvector,tsquery;real[],tsvector,tsquery,int4", "float4", |a| {
        ranked(a, rank)
    }),
    ("ts_rank_cd", "tsvector,tsquery;tsvector,tsquery,int4;real[],tsvector,tsquery;real[],tsvector,tsquery,int4", "float4", |a| {
        ranked(a, rank_cover)
    }),
    ("~ts_headline", "text,tsquery;text,tsquery,text", "text", marked),
    ("ts_headline", "regconfig,text,tsquery;regconfig,text,tsquery,text", "text", marked),
];

pub const SETS: &[SetDef] = &[("unnest", "tsvector", "lexeme text,positions int2[],weights text[]", |a, emit| {
    for lexeme in vector(a, 0)?.0 {
        let list = |items: Vec<Value>| if items.is_empty() { Value::Null } else { Array::from_items(items).into_value() };
        let positions = lexeme.places.iter().map(|p| Value::Int64(p.at as i64)).collect();
        let weights = lexeme.places.iter().map(|p| Value::Text(["D", "C", "B", "A"][p.weight as usize].into())).collect();
        if !emit(vec![Value::Text(lexeme.text), list(positions), list(weights)])? {
            break;
        }
    }
    Ok(())
})];
