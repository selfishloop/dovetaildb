//! The list that `pg_get_keywords()` gives, which is that of PostgreSQL 18.

use dovetail_common::Value;
use dovetail_sql::keywords::KEYWORDS;

use super::SetDef;

pub const SETS: &[SetDef] = &[("~pg_partition_ancestors", "regclass", "relid regclass", |_, _| Ok(())), ("pg_get_keywords", "", "word text,catcode text,barelabel bool,catdesc text,baredesc text", |_, emit| {
    let mut words: Vec<_> = KEYWORDS.iter().flat_map(|(kind, bare, words)| words.split(' ').map(move |w| (w, *kind, *bare))).collect();
    words.sort_unstable();
    for (word, kind, bare) in words {
        let meaning = match kind {
            "C" => "unreserved (cannot be function or type name)",
            "R" => "reserved",
            "T" => "reserved (can be function or type name)",
            _ => "unreserved",
        };
        let label = if bare { "can be bare label" } else { "requires AS" };
        let [word, kind, meaning, label] = [word, kind, meaning, label].map(|s| Value::Text(s.into()));
        if !emit(vec![word, kind, Value::Bool(bare), meaning, label])? {
            break;
        }
    }
    Ok(())
})];
