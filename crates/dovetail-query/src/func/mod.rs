//! All functions, operators and aggregates with their signatures, and the choice between those of
//! the same name by PostgreSQL's rules.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

use dovetail_common::{Decimal, DovetailError, Interval, Result, SqlType, Value};
use dovetail_json::DjbRef;

use crate::array::Array;
use crate::cast::{cast_kind, category, common_type, value_text, CastKind};
use crate::eval::Env;

pub mod aggregate;
pub mod array;
mod date;
mod fulltext;
pub mod hash;
pub mod json;
pub mod jsonpath;
mod keywords;
mod moment;
mod number;
pub mod pattern;
mod string;
pub(crate) use string::check_size;
pub use string::quote_ident;
mod system;
mod to_char;

/// The arguments of a call. Their number and types are those of the signature, so reading one as
/// something else is a mistake in the table of functions.
pub struct Args<'a> {
    pub values: &'a [Cow<'a, Value>],
    pub types: &'a [SqlType],
    pub ret: &'a SqlType,
    /// The columns of the rows that the function must give.
    pub columns: &'a [(String, SqlType)],
    pub env: &'a Env<'a>,
}

impl<'a> Args<'a> {
    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    fn get(&self, i: usize) -> Option<&'a Value> {
        self.values.get(i).map(|v| &**v)
    }

    pub fn value(&self, i: usize) -> &'a Value {
        &self.values[i]
    }

    fn wrong(&self, i: usize) -> DovetailError {
        DovetailError::sql("XX000", format!("argument {} is {:?}, not {:?}", i + 1, self.get(i), self.types.get(i)))
    }

    pub fn is_null(&self, i: usize) -> bool {
        matches!(self.get(i), None | Some(Value::Null))
    }

    pub fn text(&self, i: usize) -> Result<&'a str> {
        match self.get(i) {
            Some(Value::Text(s)) => Ok(s),
            _ => Err(self.wrong(i)),
        }
    }

    pub fn int(&self, i: usize) -> Result<i64> {
        match self.get(i) {
            Some(Value::Int64(n) | Value::Timestamp(n) | Value::TimestampTz(n) | Value::Time(n)) => Ok(*n),
            Some(Value::Date(n)) => Ok(*n as i64),
            _ => Err(self.wrong(i)),
        }
    }

    pub fn float(&self, i: usize) -> Result<f64> {
        match self.get(i) {
            Some(Value::Float64(n)) => Ok(*n),
            _ => Err(self.wrong(i)),
        }
    }

    pub fn decimal(&self, i: usize) -> Result<&Decimal> {
        match self.get(i) {
            Some(Value::Decimal(n)) => Ok(n),
            _ => Err(self.wrong(i)),
        }
    }

    pub fn bool(&self, i: usize) -> Result<bool> {
        match self.get(i) {
            Some(Value::Bool(b)) => Ok(*b),
            _ => Err(self.wrong(i)),
        }
    }

    pub fn bytes(&self, i: usize) -> Result<&'a [u8]> {
        match self.get(i) {
            Some(Value::Blob(b)) => Ok(b),
            _ => Err(self.wrong(i)),
        }
    }

    pub fn interval(&self, i: usize) -> Result<Interval> {
        match self.get(i) {
            Some(Value::Interval(v)) => Ok(*v),
            _ => Err(self.wrong(i)),
        }
    }

    pub fn json(&self, i: usize) -> Result<DjbRef<'a>> {
        match self.get(i) {
            Some(Value::Jsonb(b)) => DjbRef::new(b),
            _ => Err(self.wrong(i)),
        }
    }

    pub fn array(&self, i: usize) -> Result<Array> {
        match (self.get(i), self.types.get(i)) {
            (Some(Value::Array(b)), Some(SqlType::Array(item))) => Array::read(b, item),
            _ => Err(self.wrong(i)),
        }
    }

    /// The items of a `text[]`, without those that are NULL.
    pub fn texts(&self, i: usize) -> Result<Vec<String>> {
        let items = self.array(i)?.items.into_iter();
        Ok(items.filter_map(|v| if let Value::Text(s) = v { Some(s) } else { None }).collect())
    }

    /// The type of the items of an array.
    pub fn item_type(&self, i: usize) -> &'a SqlType {
        self.types.get(i).and_then(SqlType::item).unwrap_or(&SqlType::Text)
    }

    /// Any value as text, as a client sees it.
    pub fn show(&self, i: usize) -> String {
        value_text(self.value(i), &self.types[i], self.env)
    }
}

pub type Scalar = fn(&Args) -> Result<Value>;
/// Calls the function for every row until it returns false.
pub type Rows = fn(&Args, &mut dyn FnMut(Vec<Value>) -> Result<bool>) -> Result<()>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Volatility {
    /// Always the same result for the same arguments.
    Immutable,
    /// The same result within one statement.
    Stable,
    Volatile,
}

pub enum Kind {
    Scalar { call: Scalar, strict: bool },
    /// Gives rows with these columns.
    Set { call: Rows, strict: bool, columns: Vec<(&'static str, Sig)> },
    Aggregate(aggregate::Aggregate),
    Window(aggregate::WindowFunction),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Sig {
    Type(SqlType),
    /// A value of any type, which need not be that of other arguments.
    Any,
    /// All of these have one type together, which the call decides.
    Element,
    NonArray,
    Enum,
    ArrayOf,
}

pub struct Function {
    pub name: &'static str,
    pub args: Vec<Sig>,
    /// The last of `args` may occur any number of times.
    pub variadic: bool,
    pub ret: Sig,
    pub volatility: Volatility,
    pub kind: Kind,
    /// If it is an operator for two integers of the same size.
    pub arithmetic: Option<Arithmetic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
}

impl Arithmetic {
    fn of(name: &str, args: &[Sig], ret: &Sig) -> Option<Arithmetic> {
        let is_int = |sig: &Sig| matches!(sig, Sig::Type(SqlType::Int2 | SqlType::Int4 | SqlType::Int8));
        if args.len() != 2 || !args.iter().chain([ret]).all(is_int) {
            return None;
        }
        Some(match name {
            "+" => Arithmetic::Add,
            "-" => Arithmetic::Subtract,
            "*" => Arithmetic::Multiply,
            "/" => Arithmetic::Divide,
            "%" => Arithmetic::Remainder,
            _ => return None,
        })
    }

    /// Nothing if the result would be an error, which only the function itself can describe.
    #[inline]
    pub fn apply(self, x: i64, y: i64, ret: &SqlType) -> Option<i64> {
        // Processors divide small numbers much faster.
        let small = || Some((u32::try_from(x).ok()?, u32::try_from(y).ok().filter(|y| *y != 0)?));
        let result = match self {
            Arithmetic::Add => x.checked_add(y)?,
            Arithmetic::Subtract => x.checked_sub(y)?,
            Arithmetic::Multiply => x.checked_mul(y)?,
            Arithmetic::Divide => match small() {
                Some((x, y)) => (x / y) as i64,
                None => x.checked_div(y)?,
            },
            Arithmetic::Remainder => match small() {
                Some((x, y)) => (x % y) as i64,
                None => x.checked_rem(y)?,
            },
        };
        let fits = match ret {
            SqlType::Int8 => true,
            SqlType::Int4 => i32::try_from(result).is_ok(),
            SqlType::Int2 => i16::try_from(result).is_ok(),
            _ => false,
        };
        fits.then_some(result)
    }
}

/// Arguments, result and code of a function. Signatures with the same code are separated by `;`.
/// A name may start with marks: `?` if the function is also called with NULL, `~` if it is stable
/// and `!` if it is volatile.
type Def = (&'static str, &'static str, &'static str, Scalar);
/// Like [`Def`], but the result lists columns: `key text, value jsonb`.
type SetDef = (&'static str, &'static str, &'static str, Rows);

fn parse_sig(name: &str) -> Sig {
    match name {
        "any" => Sig::Any,
        "anyelement" => Sig::Element,
        "anynonarray" => Sig::NonArray,
        "anyenum" => Sig::Enum,
        "anyarray" => Sig::ArrayOf,
        "\"char\"" => Sig::Type(SqlType::InternalChar),
        "\"char\"[]" => Sig::Type(SqlType::Array(Box::new(SqlType::InternalChar))),
        _ => match name.strip_suffix("[]") {
            Some(item) => Sig::Type(SqlType::Array(Box::new(SqlType::from_name(item).expect("type")))),
            None => Sig::Type(SqlType::from_name(name).unwrap_or_else(|| panic!("unknown type {name}"))),
        },
    }
}

type Registry = HashMap<&'static str, Vec<Function>>;

fn add(registry: &mut Registry, name: &'static str, signatures: &'static str, ret: &'static str, kind: impl Fn(bool) -> Kind) {
    let bare = name.trim_start_matches(['?', '~', '!']);
    // Operators such as `~` and `?` consist only of marks.
    let (marks, bare) = if bare.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        (&name[..name.len() - bare.len()], bare)
    } else {
        match name.split_once(' ') {
            Some((marks, operator)) => (marks, operator),
            None => ("", name),
        }
    };
    let volatility = match () {
        _ if marks.contains('!') => Volatility::Volatile,
        _ if marks.contains('~') => Volatility::Stable,
        _ => Volatility::Immutable,
    };
    let (signatures, returns): (Vec<_>, Vec<_>) = (signatures.split(';').collect(), ret.split(';').collect());
    for (i, signature) in signatures.iter().enumerate() {
        let (mut args, mut variadic) = (vec![], false);
        for arg in signature.split(',').map(str::trim).filter(|a| !a.is_empty()) {
            let arg = match arg.strip_prefix("variadic ") {
                Some(rest) => {
                    variadic = true;
                    rest
                }
                None => arg,
            };
            args.push(parse_sig(arg));
        }
        let kind = kind(!marks.contains('?'));
        let ret = match &kind {
            Kind::Set { columns, .. } => match &columns[..] {
                [(_, one)] => one.clone(),
                _ => Sig::Type(SqlType::Record),
            },
            _ => parse_sig(returns.get(i).unwrap_or(&returns[0]).trim()),
        };
        let arithmetic = Arithmetic::of(bare, &args, &ret);
        registry.entry(bare).or_default().push(Function { name: bare, args, variadic, ret, volatility, kind, arithmetic });
    }
}

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut all = Registry::new();
        let scalars = [string::FUNCTIONS, pattern::FUNCTIONS, number::FUNCTIONS, date::FUNCTIONS, json::FUNCTIONS, array::FUNCTIONS, system::FUNCTIONS, fulltext::FUNCTIONS];
        for (name, args, ret, call) in scalars.into_iter().flatten() {
            add(&mut all, name, args, ret, |strict| Kind::Scalar { call: *call, strict });
        }
        for (name, args, ret, call) in [pattern::SETS, number::SETS, date::SETS, json::SETS, array::SETS, string::SETS, keywords::SETS, fulltext::SETS, system::SETS].into_iter().flatten() {
            let columns = |ret: &'static str| {
                let columns = ret.split(',').filter(|c| !c.is_empty()).map(|c| c.trim().split_once(' ').expect("column"));
                columns.map(|(name, ty)| (name, parse_sig(ty))).collect()
            };
            add(&mut all, name, args, "record", |strict| Kind::Set { call: *call, strict, columns: columns(ret) });
        }
        for (name, args, ret, kind) in aggregate::AGGREGATES {
            add(&mut all, name, args, ret, |_| Kind::Aggregate(*kind));
        }
        for (name, args, ret, kind) in aggregate::WINDOW_FUNCTIONS {
            add(&mut all, name, args, ret, |_| Kind::Window(*kind));
        }
        all
    })
}

/// The names of all functions, without operators.
pub fn names() -> impl Iterator<Item = &'static str> {
    registry().keys().copied().filter(|n| n.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// All functions of a name.
pub fn named(name: &str) -> &'static [Function] {
    registry().get(name).map_or(&[], Vec::as_slice)
}

pub fn exists(name: &str) -> bool {
    registry().contains_key(name)
}

/// A function, the types that its arguments must be converted to, and the type of the result.
pub struct Resolved {
    pub function: &'static Function,
    pub args: Vec<SqlType>,
    pub ret: SqlType,
}

impl Function {
    fn sig(&self, i: usize) -> &Sig {
        &self.args[i.min(self.args.len() - 1)]
    }

    fn accepts(&self, given: &[SqlType]) -> bool {
        let count = match self.variadic {
            true => given.len() >= self.args.len() - 1,
            false => given.len() == self.args.len(),
        };
        let fits = |(i, ty): (usize, &SqlType)| {
            *ty == SqlType::Unknown || match self.sig(i) {
                Sig::Type(to) => cast_kind(ty, to) == Some(CastKind::Implicit),
                Sig::Any | Sig::Element => true,
                Sig::NonArray => ty.item().is_none(),
                Sig::Enum => matches!(ty, SqlType::Enum(_)),
                Sig::ArrayOf => ty.item().is_some(),
            }
        };
        count && given.iter().enumerate().all(fits) && common_type(self.elements(given), "argument").is_ok()
    }

    /// The types that must become one, those of the items for arrays.
    fn elements<'t>(&'t self, given: &'t [SqlType]) -> impl Iterator<Item = &'t SqlType> {
        given.iter().enumerate().filter_map(|(i, ty)| match self.sig(i) {
            Sig::Element | Sig::NonArray | Sig::Enum => Some(ty),
            Sig::ArrayOf => ty.item(),
            _ => None,
        })
    }

    /// Types for a call with arguments that the function accepts.
    pub fn bind(&'static self, given: &[SqlType]) -> Result<Resolved> {
        let elements: Vec<&SqlType> = self.elements(given).collect();
        let element = match &elements[..] {
            [one] => (*one).clone(),
            all => common_type(all.iter().copied(), "argument").map_err(|_| missing(self.name, given))?.clone(),
        };
        let element = if element == SqlType::Unknown { SqlType::Text } else { element.base() };
        let no_element = elements.is_empty() || elements.iter().all(|t| **t == SqlType::Unknown);
        if no_element && self.args.contains(&Sig::Enum) {
            return Err(missing(self.name, given));
        }
        // These take values of types that can become one, which is text for values without a type.
        const COMPATIBLE: [&str; 7] =
            ["array_append", "array_cat", "array_position", "array_positions", "array_prepend", "array_remove", "array_replace"];
        if no_element && self.args.contains(&Sig::ArrayOf) && !COMPATIBLE.contains(&self.name) {
            let message = "could not determine polymorphic type because input has type unknown";
            return Err(DovetailError::sql("42804", message));
        }
        let to_type = |sig: &Sig, given: Option<&SqlType>| match sig {
            Sig::Type(t) => t.clone(),
            Sig::Any => given.filter(|t| **t != SqlType::Unknown).cloned().unwrap_or(SqlType::Text),
            Sig::Element | Sig::NonArray | Sig::Enum => element.clone(),
            Sig::ArrayOf => SqlType::Array(Box::new(element.clone())),
        };
        let args = given.iter().enumerate().map(|(i, ty)| to_type(self.sig(i), Some(ty))).collect();
        Ok(Resolved { function: self, args, ret: to_type(&self.ret, None) })
    }

    /// Names and types of the columns of a function that gives rows.
    pub fn columns(&self, resolved: &Resolved) -> Vec<(String, SqlType)> {
        let Kind::Set { columns, .. } = &self.kind else { return vec![] };
        let element = self.args.iter().zip(&resolved.args).find_map(|(sig, ty)| match sig {
            Sig::Element => Some(ty.clone()),
            Sig::ArrayOf => ty.item().cloned(),
            _ => None,
        });
        let to_type = |sig: &Sig| match sig {
            Sig::Type(ty) => ty.clone(),
            _ => element.clone().unwrap_or(SqlType::Text),
        };
        columns.iter().map(|(name, sig)| (name.to_string(), to_type(sig))).collect()
    }
}

fn type_names(types: &[SqlType]) -> String {
    types.iter().map(|t| t.base().to_string()).collect::<Vec<_>>().join(", ")
}

fn is_operator(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
}

fn missing(name: &str, given: &[SqlType]) -> DovetailError {
    let message = match (is_operator(name), given) {
        (false, _) => format!("function {name}({}) does not exist", type_names(given)),
        (true, [one]) => format!("operator does not exist: {name} {}", one.base()),
        (true, _) => format!("operator does not exist: {} {name} {}", given[0].base(), given[1].base()),
    };
    DovetailError::sql("42883", message)
}

/// Finds the function for a call. A quoted literal has the type `unknown`.
pub fn resolve(name: &str, given: &[SqlType]) -> Result<Resolved> {
    let given: Vec<SqlType> = given.iter().map(SqlType::base).collect();
    let all = registry().get(name).map_or(&[][..], Vec::as_slice);
    let mut candidates: Vec<&'static Function> = all.iter().filter(|f| f.accepts(&given)).collect();
    if candidates.len() > 1 {
        candidates = choose(candidates, &given);
    }
    match &candidates[..] {
        [] => Err(missing(name, &given)),
        [one] => one.bind(&given),
        _ => {
            let kind = if is_operator(name) { "operator" } else { "function" };
            Err(DovetailError::sql("42725", format!("{kind} is not unique: {name}({})", type_names(&given))))
        }
    }
}

fn is_preferred(ty: &SqlType) -> bool {
    matches!(ty, SqlType::Bool | SqlType::Text | SqlType::Float8 | SqlType::TimestampTz(_) | SqlType::Interval | SqlType::Oid)
}

/// PostgreSQL's `func_select_candidate`.
fn choose(mut candidates: Vec<&'static Function>, given: &[SqlType]) -> Vec<&'static Function> {
    let sig_type = |f: &Function, i: usize| match f.sig(i) {
        Sig::Type(ty) => Some(ty.clone()),
        _ => None,
    };
    let is_exact = |f: &&'static Function, given: &[SqlType]| {
        !f.variadic && given.iter().enumerate().all(|(i, ty)| sig_type(f, i).as_ref() == Some(ty))
    };
    let known: Vec<usize> = (0..given.len()).filter(|&i| given[i] != SqlType::Unknown).collect();
    let mut assumed = given.to_vec();
    // An unknown operand is first assumed to have the type of the other one.
    if let ([a, b], [one]) = (given, &known[..]) {
        if a != b && candidates[0].name.chars().all(|c| !c.is_alphanumeric()) {
            assumed.fill(given[*one].clone());
        }
    }
    if let Some(exact) = candidates.iter().find(|f| is_exact(f, &assumed)) {
        return vec![exact];
    }
    let mut keep_best = |score: &dyn Fn(&Function) -> usize| {
        let best = candidates.iter().map(|f| score(f)).max().unwrap_or(0);
        candidates.retain(|f| score(f) == best);
        candidates.len() == 1
    };
    if keep_best(&|f| known.iter().filter(|&&i| sig_type(f, i).as_ref() == Some(&given[i])).count()) {
        return candidates;
    }
    let good = |f: &Function, i: usize| sig_type(f, i).is_some_and(|t| t == given[i] || is_preferred(&t));
    if keep_best(&|f| known.iter().filter(|&&i| good(f, i)).count()) {
        return candidates;
    }
    // For an unknown argument a string is the best guess, else the category that all have.
    for i in (0..given.len()).filter(|i| given[*i] == SqlType::Unknown) {
        let categories: Vec<Option<u8>> = candidates.iter().map(|f| sig_type(f, i).map(|t| category(&t))).collect();
        let wanted = match categories.contains(&Some(b'S')) {
            true => Some(b'S'),
            false if categories.iter().all(|c| *c == categories[0]) => categories[0],
            false => continue,
        };
        let has_category = |f: &Function| sig_type(f, i).map(|t| category(&t)) == wanted;
        let preferred = |f: &Function| has_category(f) && sig_type(f, i).is_some_and(|t| is_preferred(&t));
        if candidates.iter().any(|f| preferred(f)) {
            candidates.retain(|f| preferred(f));
        } else {
            candidates.retain(|f| has_category(f));
        }
    }
    if candidates.len() > 1 && !known.is_empty() && known.iter().all(|&i| given[i] == given[known[0]]) {
        // The unknown ones may have the type of the others too, if only one function takes that.
        let same = vec![given[known[0]].clone(); given.len()];
        let mut matching = candidates.iter().filter(|f| f.accepts(&same));
        if let (Some(found), None) = (matching.next(), matching.next()) {
            return vec![found];
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use SqlType::*;

    /// Every function can be found with exactly the types that it declares.
    #[test]
    fn table_is_consistent() {
        for (name, functions) in registry() {
            for (i, f) in functions.iter().enumerate() {
                assert!(functions[..i].iter().all(|g| g.args != f.args || g.variadic != f.variadic), "{name} twice");
            }
        }
    }

    /// The choices are PostgreSQL's.
    #[test]
    fn chooses_like_postgresql() {
        let list = |t| Array(Box::new(t));
        for (name, given, expected) in [
            ("+", vec![Int4, Int4], Ok(Int4)),
            ("+", vec![Int2, Int8], Ok(Int8)),
            ("+", vec![Int4, Numeric(Some((5, 2)))], Ok(Numeric(None))),
            ("+", vec![Float4, Int4], Ok(Float8)),
            ("+", vec![Numeric(None), Float8], Ok(Float8)),
            ("+", vec![Int4, Unknown], Ok(Int4)),
            ("+", vec![Date, Int4], Ok(Date)),
            ("+", vec![Date, Interval], Ok(Timestamp(None))),
            ("-", vec![Date, Date], Ok(Int4)),
            ("-", vec![Timestamp(None), Date], Ok(Interval)),
            ("-", vec![TimestampTz(None), Unknown], Ok(Interval)),
            ("+", vec![Timestamp(None), Int4], Err("42883")),
            ("+", vec![Date, Int8], Err("42883")),
            ("+", vec![Text, Int4], Err("42883")),
            ("*", vec![Interval, Int4], Ok(Interval)),
            ("||", vec![Unknown, Unknown], Ok(Text)),
            ("||", vec![Int4, Unknown], Ok(Text)),
            ("||", vec![Varchar(None), Varchar(None)], Ok(Text)),
            ("||", vec![Int4, Int4], Err("42883")),
            ("||", vec![list(Int4), Int4], Ok(list(Int4))),
            ("||", vec![list(Int4), Numeric(None)], Ok(list(Numeric(None)))),
            ("||", vec![list(Int4), list(Int4)], Ok(list(Int4))),
            ("||", vec![list(Int4), Unknown], Ok(list(Int4))),
            ("||", vec![Unknown, list(Text)], Ok(list(Text))),
            ("||", vec![Jsonb, Unknown], Ok(Jsonb)),
            ("->", vec![Jsonb, Unknown], Ok(Jsonb)),
            ("->", vec![Unknown, Unknown], Err("42725")),
            ("->>", vec![Json, Int4], Ok(Text)),
            ("@>", vec![list(Int4), list(Int4)], Ok(Bool)),
            ("round", vec![Int4], Ok(Float8)),
            ("round", vec![Int4, Int4], Ok(Numeric(None))),
            ("round", vec![Float8, Int4], Err("42883")),
            ("sqrt", vec![Int4], Ok(Float8)),
            ("sqrt", vec![Numeric(None)], Ok(Numeric(None))),
            ("log", vec![Int4, Int4], Ok(Numeric(None))),
            ("mod", vec![Int4, Int8], Ok(Int8)),
            ("abs", vec![Int4], Ok(Int4)),
            ("div", vec![Int4, Int4], Ok(Numeric(None))),
            ("lower", vec![Varchar(None)], Ok(Text)),
            ("lower", vec![Int4], Err("42883")),
            ("length", vec![Unknown], Ok(Int4)),
            ("date_trunc", vec![Unknown, Date], Ok(TimestampTz(None))),
            ("date_trunc", vec![Unknown, Timestamp(None)], Ok(Timestamp(None))),
            ("extract", vec![Unknown, Date], Ok(Numeric(None))),
            ("sum", vec![Int4], Ok(Int8)),
            ("sum", vec![Int8], Ok(Numeric(None))),
            ("avg", vec![Int4], Ok(Numeric(None))),
            ("max", vec![Varchar(None)], Ok(Text)),
            ("max", vec![Bool], Err("42883")),
            ("array_agg", vec![Date], Ok(list(Date))),
            ("nope", vec![], Err("42883")),
        ] {
            let result = resolve(name, &given).map(|r| r.ret).map_err(|e| match e {
                DovetailError::Sql { code, .. } => code,
                other => panic!("{other}"),
            });
            assert_eq!(result, expected, "{name} {given:?}");
        }
    }
}
