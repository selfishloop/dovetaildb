//! Named arguments of the built-in functions: `make_interval(days => 10)`.

use dovetail_common::{DovetailError, Result, SqlType};

use crate::ast::{Expr, Literal};

/// Functions with the names of their parameters as in PostgreSQL 18, those with a default as `name=value`.
const FUNCTIONS: &[(&str, &str)] = &[
    ("array_sort", "array,descending"),
    ("array_sort", "array,descending,nulls_first"),
    ("json_object_agg", "key,value"),
    ("jsonb_object_agg", "key,value"),
    ("json_strip_nulls", "target,strip_in_arrays=false"),
    ("jsonb_strip_nulls", "target,strip_in_arrays=false"),
    ("json_populate_record", "base,from_json,use_json_as_text=false"),
    ("json_populate_recordset", "base,from_json,use_json_as_text=false"),
    ("json_array_elements", "from_json"),
    ("json_array_elements_text", "from_json"),
    ("jsonb_array_elements", "from_json"),
    ("jsonb_array_elements_text", "from_json"),
    ("json_each", "from_json"),
    ("json_each_text", "from_json"),
    ("jsonb_each", "from_json"),
    ("jsonb_each_text", "from_json"),
    ("jsonb_insert", "jsonb_in,path,replacement,insert_after=false"),
    ("jsonb_path_exists", "target,path,vars={},silent=false"),
    ("jsonb_path_exists_tz", "target,path,vars={},silent=false"),
    ("jsonb_path_match", "target,path,vars={},silent=false"),
    ("jsonb_path_match_tz", "target,path,vars={},silent=false"),
    ("jsonb_path_query", "target,path,vars={},silent=false"),
    ("jsonb_path_query_tz", "target,path,vars={},silent=false"),
    ("jsonb_path_query_array", "target,path,vars={},silent=false"),
    ("jsonb_path_query_array_tz", "target,path,vars={},silent=false"),
    ("jsonb_path_query_first", "target,path,vars={},silent=false"),
    ("jsonb_path_query_first_tz", "target,path,vars={},silent=false"),
    ("jsonb_set", "jsonb_in,path,replacement,create_if_missing=true"),
    ("jsonb_set_lax", "jsonb_in,path,replacement,create_if_missing=true,null_value_treatment=use_json_null"),
    ("make_date", "year,month,day"),
    ("make_interval", "years=0,months=0,weeks=0,days=0,hours=0,mins=0,secs=0.0"),
    ("make_time", "hour,min,sec"),
    ("make_timestamp", "year,month,mday,hour,min,sec"),
    ("make_timestamptz", "year,month,mday,hour,min,sec"),
    ("make_timestamptz", "year,month,mday,hour,min,sec,timezone"),
    ("parse_ident", "str,strict=true"),
    ("random", "min,max"),
    ("random_normal", "mean=0.0,stddev=1.0"),
    ("regexp_count", "string,pattern"),
    ("regexp_count", "string,pattern,start"),
    ("regexp_count", "string,pattern,start,flags"),
    ("regexp_instr", "string,pattern"),
    ("regexp_instr", "string,pattern,start"),
    ("regexp_instr", "string,pattern,start,N"),
    ("regexp_instr", "string,pattern,start,N,endoption"),
    ("regexp_instr", "string,pattern,start,N,endoption,flags"),
    ("regexp_instr", "string,pattern,start,N,endoption,flags,subexpr"),
    ("regexp_like", "string,pattern"),
    ("regexp_like", "string,pattern,flags"),
    ("regexp_match", "string,pattern"),
    ("regexp_match", "string,pattern,flags"),
    ("regexp_matches", "string,pattern"),
    ("regexp_matches", "string,pattern,flags"),
    ("regexp_replace", "string,pattern,replacement"),
    ("regexp_replace", "string,pattern,replacement,flags"),
    ("regexp_replace", "string,pattern,replacement,start"),
    ("regexp_replace", "string,pattern,replacement,start,N"),
    ("regexp_replace", "string,pattern,replacement,start,N,flags"),
    ("regexp_split_to_array", "string,pattern"),
    ("regexp_split_to_array", "string,pattern,flags"),
    ("regexp_split_to_table", "string,pattern"),
    ("regexp_split_to_table", "string,pattern,flags"),
    ("regexp_substr", "string,pattern"),
    ("regexp_substr", "string,pattern,start"),
    ("regexp_substr", "string,pattern,start,N"),
    ("regexp_substr", "string,pattern,start,N,flags"),
    ("regexp_substr", "string,pattern,start,N,flags,subexpr"),
    ("string_agg", "value,delimiter"),
    ("uuidv7", "shift"),
];

fn default(text: &str) -> Expr {
    match text {
        "true" | "false" => Expr::Literal(Literal::Bool(text == "true")),
        "{}" => {
            Expr::Cast { expr: Box::new(Expr::Literal(Literal::String(text.into()))), ty: SqlType::Jsonb }
        }
        _ => match (text.parse(), text.parse::<f64>()) {
            (Ok(n), _) => Expr::Literal(Literal::Int(n)),
            (_, Ok(_)) => Expr::Cast { expr: Box::new(Expr::Literal(Literal::String(text.into()))), ty: SqlType::Float8 },
            _ => Expr::Literal(Literal::String(text.into())),
        },
    }
}

/// Puts named arguments at their places.
pub(super) fn arrange(function: &str, given: Vec<(Option<String>, Expr)>) -> Result<Vec<Expr>> {
    let first = given.iter().position(|(name, _)| name.is_some()).unwrap_or(given.len());
    // Only this one is often called with fewer arguments than it has here.
    if first == given.len() && (function != "make_interval" || first >= 7) {
        return Ok(given.into_iter().map(|(_, e)| e).collect());
    }
    if given[first..].iter().any(|(name, _)| name.is_none()) {
        return Err(DovetailError::syntax("positional argument cannot follow named argument"));
    }
    for (i, (name, _)) in given.iter().enumerate().skip(first) {
        if given[..i].iter().any(|(other, _)| other == name) {
            let message = format!("argument name \"{}\" used more than once", name.as_deref().unwrap_or_default());
            return Err(DovetailError::syntax(message));
        }
    }
    'functions: for (_, parameters) in FUNCTIONS.iter().filter(|(name, _)| *name == function) {
        let parameters: Vec<(&str, Option<&str>)> =
            parameters.split(',').map(|p| p.split_once('=').map_or((p, None), |(name, value)| (name, Some(value)))).collect();
        let place = |name: &Option<String>| parameters.iter().skip(first).position(|p| Some(p.0) == name.as_deref());
        if first > parameters.len() || given[first..].iter().any(|(name, _)| place(name).is_none()) {
            continue;
        }
        let mut args: Vec<Expr> = given[..first].iter().map(|(_, e)| e.clone()).collect();
        for (name, value) in &parameters[first..] {
            match (given.iter().find(|(n, _)| n.as_deref() == Some(*name)), value) {
                (Some((_, e)), _) => args.push(e.clone()),
                (None, Some(value)) => args.push(default(value)),
                (None, None) => continue 'functions,
            }
        }
        return Ok(args);
    }
    let names: Vec<_> = given[first..].iter().map(|(name, _)| format!("{} => ..", name.as_deref().unwrap_or_default())).collect();
    Err(DovetailError::sql("42883", format!("function {function}({}) does not exist", names.join(", "))))
}
