//! The system tables `pg_catalog` and `information_schema`, and functions about the database and the
//! session.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use dovetail_common::sql_type::{EnumType, LABEL_STEP, PINNED_TYPE};
use dovetail_common::timezone::{self, Zone};
use dovetail_common::{DovetailError, Interval, Result, SqlType, Value};
use dovetail_query::analyze::Analyzer;
use dovetail_query::array::Array;
use dovetail_query::cast::{self, Names};
use dovetail_query::eval::Database as _;
use dovetail_query::fulltext::Config;
use dovetail_query::plan::{Relation, Row, Table, TableColumn, EXPRESSION};
use dovetail_sql::{CheckOption, ConstraintFlags, ForeignKeyAction, TriggerEvent, TriggerTiming};

use crate::catalog::{Constraint, ConstraintKind, Sequence, TableEntry, Trigger, View, FIRST_OID};
use crate::definitions;
use crate::json_index::{JsonIndex, JsonIndexKind};
use crate::session::{full_name, parse_name, split_name, Context};

/// The role of the user, who owns everything.
pub(crate) const OWNER: i64 = 10;
/// The roles that every PostgreSQL has. Nobody can be a member of one here.
const ROLES: [(i64, &str); 16] = [
    (3373, "pg_monitor"),
    (3374, "pg_read_all_settings"),
    (3375, "pg_read_all_stats"),
    (3377, "pg_stat_scan_tables"),
    (4200, "pg_signal_backend"),
    (4544, "pg_checkpoint"),
    (4550, "pg_use_reserved_connections"),
    (4569, "pg_read_server_files"),
    (4570, "pg_write_server_files"),
    (4571, "pg_execute_server_program"),
    (6171, "pg_database_owner"),
    (6181, "pg_read_all_data"),
    (6182, "pg_write_all_data"),
    (6304, "pg_create_subscription"),
    (6337, "pg_maintain"),
    (6392, "pg_signal_autovacuum_worker"),
];
const DATABASE_OWNER: i64 = 6171;
/// Name, version and description of the extensions whose functions are built in.
pub(crate) const EXTENSIONS: [(&str, &str, &str); 2] = [
    ("pgcrypto", "1.4", "cryptographic functions"),
    ("uuid-ossp", "1.1", "generate universally unique identifiers (UUIDs)"),
];
const PG_CATALOG: i64 = 11;
const PUBLIC: i64 = 2200;
const INFORMATION_SCHEMA: i64 = 13300;
const PG_TOAST: i64 = 99;
const DATABASE: i64 = 5;
/// Schemas for temporary tables have numbers from here on.
const TEMPORARY_SCHEMAS: i64 = 0x3000_0000;
/// Objects that belong to a table have numbers that follow from its own.
const PARTS: i64 = 0x4000_0000;
const PARTS_OF_TABLE: i64 = 8192;
const KEY_INDEX: i64 = 2047;
const CONSTRAINTS: i64 = 2048;
const DEFAULTS: i64 = 4096;
const NOT_NULLS: i64 = 6144;
/// Tables and views have a type for their rows and one for arrays of them, which only the catalogs know.
const ROW_TYPES: i64 = PARTS * 2 + PARTS / 2;
const DEFAULT_COLLATION: i64 = 100;

// The numbers of some system tables.
const PG_CLASS: i64 = 1259;
const PG_TYPE: i64 = 1247;
const PG_NAMESPACE: i64 = 2615;
const PG_ATTRDEF: i64 = 2604;
const PG_CONSTRAINT: i64 = 2606;

fn part(table: &TableEntry, number: i64) -> i64 {
    PARTS + (table.id as i64 * PARTS_OF_TABLE) % PARTS + number
}

fn row_type(relation: i64) -> i64 {
    ROW_TYPES + (relation - FIRST_OID) * 2 % (PARTS / 2)
}

/// The table or view to which a row type belongs, and if it is the type of the arrays.
pub(crate) fn relation_of_type(cx: &Context, oid: i64) -> Option<(String, bool)> {
    if !(ROW_TYPES..ROW_TYPES + PARTS / 2).contains(&oid) {
        return None;
    }
    let id = (oid - ROW_TYPES) / 2;
    let table = cx.catalog.tables.values().find(|t| t.id as i64 == id).map(|t| t.name());
    let name = table.or_else(|| cx.catalog.views.iter().find(|(_, v)| v.id as i64 == id).map(|(name, _)| &name[..]))?;
    Some((name.to_owned(), oid % 2 == 1))
}

struct SystemTable {
    name: &'static str,
    oid: i64,
    kind: &'static str,
    table: Arc<Table>,
    /// Rows that are always there.
    fixed: Vec<Vec<&'static str>>,
}

fn type_of(code: &str) -> SqlType {
    if let Some(item) = code.strip_suffix("[]") {
        return SqlType::Array(Box::new(type_of(item)));
    }
    match code {
        "b" => SqlType::Bool,
        "s" => SqlType::Int2,
        "i" => SqlType::Int4,
        "l" => SqlType::Int8,
        "f" => SqlType::Float4,
        "d" => SqlType::Float8,
        "o" => SqlType::Oid,
        "n" => SqlType::Name,
        "v" => SqlType::Varchar(None),
        "v3" => SqlType::Varchar(Some(3)),
        "z" => SqlType::TimestampTz(None),
        "z2" => SqlType::TimestampTz(Some(2)),
        "c" => SqlType::InternalChar,
        "x" => SqlType::Xid,
        "a" => SqlType::AclItem,
        "N" => SqlType::NodeTree,
        "I" => SqlType::Interval,
        "B" => SqlType::Bytea,
        "p" => SqlType::RegProc,
        "y" => SqlType::RegType,
        "S" => SqlType::Vector(Box::new(SqlType::Int2)),
        "O" => SqlType::Vector(Box::new(SqlType::Oid)),
        _ => SqlType::Text,
    }
}

/// The tables as PostgreSQL 18 has them. Each line is a table with its number, kind and columns, or a row
/// of one after `=`. The codes of types are in [`type_of`].
fn tables() -> &'static Vec<SystemTable> {
    static TABLES: OnceLock<Vec<SystemTable>> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut all: Vec<SystemTable> = vec![];
        for line in include_str!("system_tables.txt").lines() {
            if let Some(row) = line.strip_prefix('=') {
                let mut values = row.split('\t');
                let name = values.next().unwrap_or_default();
                if let Some(table) = all.iter_mut().find(|t| t.name.strip_prefix("pg_catalog.") == Some(name)) {
                    table.fixed.push(values.collect());
                }
                continue;
            }
            let mut parts = line.split(' ');
            let (Some(name), Some(oid), Some(kind)) = (parts.next(), parts.next(), parts.next()) else { continue };
            let columns = parts.filter_map(|c| c.split_once(':')).map(|(name, code)| TableColumn {
                name: name.to_owned(),
                ty: type_of(code.trim_end_matches('?')),
                nullable: code.ends_with('?'),
            });
            let oid = oid.parse().unwrap_or(0);
            let table = Table {
                name: name.to_owned(),
                oid,
                columns: columns.collect(),
                key: None,
                primary_key: vec![],
                expressions: vec![],
                indexes: vec![],
                is_materialized: false,
                rows: 100,
                handle: Arc::new(name),
            };
            all.push(SystemTable { name, oid, kind, table: Arc::new(table), fixed: vec![] });
        }
        all
    })
}

fn find(name: &str) -> Option<&'static SystemTable> {
    if split_name(name).0 == "public" && !name.starts_with("pg_") {
        return None;
    }
    let name = if name.contains('.') { Cow::Borrowed(name) } else { Cow::Owned(format!("pg_catalog.{name}")) };
    tables().iter().find(|t| t.name == name)
}

pub(crate) fn relation(_: &Context, name: &str) -> Result<Option<Relation>> {
    Ok(find(name).map(|t| Relation::Table(t.table.clone())))
}

// ---------------------------------------------------------------------------------------------
// Names and numbers
// ---------------------------------------------------------------------------------------------

/// Everything that is in `pg_class`.
enum Object<'c> {
    Table(&'c Arc<TableEntry>),
    /// `None` for the primary key that is the key of the rows in storage.
    Index(&'c Arc<TableEntry>, Option<&'c JsonIndex>),
    View(&'c View),
    Sequence(&'c Sequence),
    System(&'static SystemTable),
}

struct Item<'c> {
    name: Cow<'c, str>,
    oid: i64,
    object: Object<'c>,
}

fn indexes_of(table: &Arc<TableEntry>) -> Vec<Item<'_>> {
    let mut all = vec![];
    if let (Some((key, _)), Some(_)) = (table.primary_key(), table.key) {
        let name = full_name(split_name(table.name()).0, &key.name);
        all.push(Item { name: name.into(), oid: part(table, KEY_INDEX), object: Object::Index(table, None) });
    }
    for (i, index) in table.indexes.iter().enumerate() {
        let name = Cow::Borrowed(&index.name[..]);
        all.push(Item { name, oid: part(table, i as i64), object: Object::Index(table, Some(index)) });
    }
    all
}

/// Temporary tables of other sessions are not shown.
fn is_shown(cx: &Context, name: &str) -> bool {
    !crate::session::is_temporary(name) || split_name(name).0 == cx.session.temporary_schema()
}

/// Which columns of a view can be written to. `None` if rows cannot be deleted through it either.
fn updatable_columns(cx: &Context, view: &View) -> Option<Vec<bool>> {
    Analyzer::new(cx, vec![]).view_columns(&view.name).ok()
}

/// Which columns of a relation can be written to, as [`updatable_columns`]. `None` for other relations.
fn updatable_in(cx: &Context, oid: i64) -> Option<Vec<bool>> {
    let object = objects(cx).into_iter().find(|item| item.oid == oid)?.object;
    match object {
        Object::Table(t) if t.materialized.is_some() => None,
        Object::Table(t) => Some(vec![true; t.columns.len()]),
        Object::View(v) => updatable_columns(cx, v),
        Object::System(s) if s.kind == "r" => Some(vec![true; s.table.columns.len()]),
        _ => None,
    }
}

fn user_objects<'c>(cx: &'c Context) -> Vec<Item<'c>> {
    let mut all = vec![];
    for table in cx.catalog.tables.values().filter(|t| is_shown(cx, t.name())) {
        all.push(Item { name: table.name().into(), oid: table.oid(), object: Object::Table(table) });
        all.extend(indexes_of(table));
    }
    for view in cx.catalog.views.values().filter(|v| is_shown(cx, &v.name)) {
        all.push(Item { name: (&view.name[..]).into(), oid: FIRST_OID + view.id as i64, object: Object::View(view) });
    }
    for sequence in cx.catalog.sequences.values().filter(|s| is_shown(cx, &s.name)) {
        all.push(Item { name: (&sequence.name[..]).into(), oid: sequence.oid(), object: Object::Sequence(sequence) });
    }
    all
}

fn objects<'c>(cx: &'c Context) -> Vec<Item<'c>> {
    let system = tables().iter().map(|t| Item { name: t.name.into(), oid: t.oid, object: Object::System(t) });
    user_objects(cx).into_iter().chain(system).collect()
}

pub(crate) fn relation_name(cx: &Context, oid: i64) -> Option<String> {
    if let Some(table) = tables().iter().find(|t| t.oid == oid) {
        // The schema is always looked up.
        return Some(table.name.strip_prefix("pg_catalog.").unwrap_or(table.name).to_owned());
    }
    user_objects(cx).into_iter().find(|i| i.oid == oid).map(|i| i.name.into_owned())
}

pub(crate) fn relation_oid(cx: &Context, name: &str) -> Option<i64> {
    let all = user_objects(cx);
    if let Some(found) = cx.resolve(name, &|n| all.iter().any(|i| i.name == n)) {
        return all.iter().find(|i| i.name == found).map(|i| i.oid);
    }
    find(name).map(|t| t.oid)
}

fn schemas(cx: &Context) -> Vec<(String, i64)> {
    let mut all = vec![
        ("pg_catalog".to_owned(), PG_CATALOG),
        ("pg_toast".to_owned(), PG_TOAST),
        ("public".to_owned(), PUBLIC),
        ("information_schema".to_owned(), INFORMATION_SCHEMA),
    ];
    all.extend(cx.catalog.schemas.iter().map(|(name, id)| (name.clone(), FIRST_OID + *id as i64)));
    all.push((cx.session.temporary_schema(), TEMPORARY_SCHEMAS + cx.session.id as i64));
    all
}

pub(crate) fn schema_name(cx: &Context, oid: i64) -> Option<String> {
    schemas(cx).into_iter().find(|s| s.1 == oid).map(|s| s.0)
}

pub(crate) fn schema_oid(cx: &Context, name: &str) -> Option<i64> {
    schemas(cx).into_iter().find(|s| s.0 == name).map(|s| s.1)
}

/// The names and types of the columns of a view.
fn view_columns(cx: &Context, view: &View) -> Vec<(String, SqlType)> {
    match Analyzer::new(cx, vec![]).select(&view.query) {
        Ok(query) => view.columns.iter().cloned().zip(query.columns.into_iter().map(|c| c.1)).collect(),
        // A table that it uses may be gone.
        Err(_) => view.columns.iter().map(|name| (name.clone(), SqlType::Unknown)).collect(),
    }
}

// ---------------------------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------------------------

fn text(s: impl Into<String>) -> Value {
    Value::Text(s.into())
}

fn yes_no(b: bool) -> Value {
    text(if b { "YES" } else { "NO" })
}

/// Column numbers as they are in `pg_constraint` and, counted from 0, in `pg_index`.
fn numbers(values: impl Iterator<Item = i64>, lower: i32) -> Value {
    let items: Vec<Value> = values.map(Value::Int64).collect();
    let dims = if items.is_empty() { vec![] } else { vec![(items.len(), lower)] };
    Array { dims, items }.into_value()
}

fn empty_value(ty: &SqlType) -> Value {
    match ty {
        SqlType::Bool => Value::Bool(false),
        SqlType::Text | SqlType::Name | SqlType::Varchar(_) | SqlType::InternalChar => text(""),
        SqlType::Float4 | SqlType::Float8 => Value::Float64(0.0),
        SqlType::Bytea => Value::Blob(vec![]),
        SqlType::Array(_) | SqlType::Vector(_) => Array::default().into_value(),
        _ => Value::Int64(0),
    }
}

struct Rows<'t> {
    table: &'t Table,
    rows: Vec<Row>,
}

impl Rows<'_> {
    /// Adds a row. Columns without a value are NULL, or false, 0 or empty if they cannot be.
    fn add(&mut self, values: &[(&str, Value)]) {
        let mut row: Row = self.table.columns.iter().map(|c| if c.nullable { Value::Null } else { empty_value(&c.ty) }).collect();
        for (name, value) in values {
            let at = self.table.columns.iter().position(|c| c.name == *name);
            debug_assert!(at.is_some(), "{} has no column {name}", self.table.name);
            if let Some(at) = at {
                row[at] = value.clone();
            }
        }
        self.rows.push(row);
    }
}

fn fixed_rows(cx: &Context, system: &SystemTable) -> Result<Vec<Row>> {
    let function = |name: &str| {
        let proc = tables().iter().find(|t| t.name == "pg_catalog.pg_proc");
        let row = proc.and_then(|t| t.fixed.iter().find(|r| r.get(1) == Some(&name)));
        Value::Int64(row.and_then(|r| r[0].parse().ok()).unwrap_or(0))
    };
    let value = |text: &&str, ty: &SqlType| match ty {
        _ if *text == "\\N" => Ok(Value::Null),
        SqlType::RegProc => Ok(function(text)),
        SqlType::Array(_) if !text.starts_with('{') => cast::parse(&format!("{{{}}}", text.replace(' ', ",")), ty, false, cx),
        ty => cast::parse(text, ty, false, cx),
    };
    system.fixed.iter().map(|row| row.iter().zip(&system.table.columns).map(|(v, c)| value(v, &c.ty)).collect()).collect()
}

/// The name of a function of the system, for `regproc`.
/// The numbers of the functions with a name, with or without `pg_catalog`.
pub(crate) fn functions(name: &str) -> Vec<i64> {
    let short = name.strip_prefix("pg_catalog.").unwrap_or(name);
    let proc = tables().iter().find(|t| t.name == "pg_catalog.pg_proc");
    let rows = proc.into_iter().flat_map(|t| &t.fixed).filter(|r| r.get(1) == Some(&short));
    rows.filter_map(|r| r[0].parse().ok()).collect()
}

pub(crate) fn function_name(oid: i64) -> Option<&'static str> {
    let proc = tables().iter().find(|t| t.name == "pg_catalog.pg_proc")?;
    let number = oid.to_string();
    proc.fixed.iter().find(|r| r.first() == Some(&&number[..])).and_then(|r| r.get(1).copied())
}

fn fixed_types() -> impl Iterator<Item = &'static Vec<&'static str>> {
    tables().iter().filter(|t| t.name == "pg_catalog.pg_type").flat_map(|t| &t.fixed)
}

pub(crate) fn type_name(oid: i64) -> Option<&'static str> {
    fixed_types().find(|r| r[0].parse() == Ok(oid)).map(|r| r[1])
}

pub(crate) fn type_oid(name: &str) -> Option<i64> {
    fixed_types().find(|r| r[1] == name).and_then(|r| r[0].parse().ok())
}

fn action_code(action: ForeignKeyAction) -> &'static str {
    match action {
        ForeignKeyAction::NoAction => "a",
        ForeignKeyAction::Restrict => "r",
        ForeignKeyAction::Cascade => "c",
        ForeignKeyAction::SetNull => "n",
        ForeignKeyAction::SetDefault => "d",
    }
}

fn action_name(action: ForeignKeyAction) -> &'static str {
    match action {
        ForeignKeyAction::NoAction => "NO ACTION",
        ForeignKeyAction::Restrict => "RESTRICT",
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::SetDefault => "SET DEFAULT",
    }
}

fn collation(ty: &SqlType) -> i64 {
    match ty {
        SqlType::Array(item) => collation(item),
        SqlType::Text | SqlType::Varchar(_) | SqlType::Char(_) => DEFAULT_COLLATION,
        SqlType::Name => 950,
        _ => 0,
    }
}

/// The class of operators that an index uses for a column.
fn operator_class(ty: &SqlType, kind: &JsonIndexKind) -> i64 {
    let oid = match (kind, ty) {
        (JsonIndexKind::Gin, SqlType::TsVector) => return 10073,
        (JsonIndexKind::Gin, _) => return 10090,
        (_, SqlType::Array(_)) => 2277,
        (_, SqlType::Varchar(_)) => 25,
        (_, SqlType::Enum(_)) => 3500,
        (_, ty) => ty.oid() as i64,
    }
    .to_string();
    let classes = tables().iter().find(|t| t.name == "pg_catalog.pg_opclass");
    let is_default = |r: &&Vec<&str>| r[1] == "403" && r[6] == oid && r[7] == "t";
    classes.and_then(|t| t.fixed.iter().find(is_default)).and_then(|r| r[0].parse().ok()).unwrap_or(0)
}

/// The number of the index that keeps a constraint.
fn index_of(table: &TableEntry, constraint: &Constraint) -> i64 {
    let at = table.indexes.iter().position(|i| split_name(&i.name).1 == constraint.name);
    match (&constraint.kind, at) {
        (_, Some(at)) => part(table, at as i64),
        (ConstraintKind::PrimaryKey(_), None) => part(table, KEY_INDEX),
        _ => 0,
    }
}

/// The unique constraint or index of the other table that a foreign key uses.
fn referenced_index<'t>(table: &'t TableEntry, columns: &[usize]) -> Option<&'t Constraint> {
    let mut wanted = columns.to_vec();
    wanted.sort_unstable();
    table.constraints.iter().find(|c| match &c.kind {
        ConstraintKind::PrimaryKey(own) | ConstraintKind::Unique { columns: own, .. } => {
            let mut own = own.clone();
            own.sort_unstable();
            own == wanted
        }
        _ => false,
    })
}

fn live_rows(table: &TableEntry) -> i64 {
    table.state.rows.load(Ordering::Relaxed).max(0)
}

fn size_of_tree(tree: &dovetail_storage::BTree) -> Result<i64> {
    Ok(tree.all_pages()?.len() as i64 * dovetail_storage::PAGE_SIZE as i64)
}

/// Length, precision and so on, for the views of `information_schema`.
fn type_details(ty: &SqlType) -> Vec<(&'static str, Value)> {
    let mut out = vec![];
    let int = |n: i64| Value::Int64(n);
    match ty {
        SqlType::Varchar(n) | SqlType::Char(n) => {
            if let Some(n) = n {
                out.push(("character_maximum_length", int(*n as i64)));
            }
            out.push(("character_octet_length", int(n.map_or(1 << 30, |n| n as i64 * 4))));
        }
        SqlType::Text => out.push(("character_octet_length", int(1 << 30))),
        SqlType::Int2 | SqlType::Int4 | SqlType::Int8 => {
            out.push(("numeric_precision", int(ty.size() as i64 * 8)));
            out.push(("numeric_precision_radix", int(2)));
            out.push(("numeric_scale", int(0)));
        }
        SqlType::Float4 | SqlType::Float8 => {
            out.push(("numeric_precision", int(if *ty == SqlType::Float4 { 24 } else { 53 })));
            out.push(("numeric_precision_radix", int(2)));
        }
        SqlType::Numeric(limits) => {
            if let Some((precision, scale)) = limits {
                out.push(("numeric_precision", int(*precision as i64)));
                out.push(("numeric_scale", int(*scale as i64)));
            }
            out.push(("numeric_precision_radix", int(10)));
        }
        SqlType::Date => out.push(("datetime_precision", int(0))),
        SqlType::Time(n) | SqlType::Timestamp(n) | SqlType::TimestampTz(n) => {
            out.push(("datetime_precision", int(n.unwrap_or(6) as i64)));
        }
        SqlType::Interval => out.push(("datetime_precision", int(6))),
        _ => {}
    }
    out
}

/// The name of a type in `pg_type`.
fn internal_name(ty: &SqlType) -> String {
    if let Some(own) = ty.enumeration() {
        return if ty.item().is_some() { array_name(own.short_name()) } else { own.short_name().to_owned() };
    }
    type_name(ty.oid() as i64).unwrap_or_default().to_owned()
}

/// The name of the type of arrays of a type.
fn array_name(item: &str) -> String {
    let mut name = format!("_{item}");
    while name.len() > 63 {
        name.pop();
    }
    name
}

/// The number of a label in `pg_enum`.
fn label_oid(ty: &EnumType, label: usize) -> i64 {
    PARTS * 3 + PARTS / 2 + (ty.oid as i64 * PARTS_OF_TABLE) % (PARTS / 2) + label as i64
}

/// Writes types in stored texts by the names that they have now.
fn show_types(cx: &Context, value: &mut Value) {
    if let Value::Text(s) = value {
        if s.contains(PINNED_TYPE) {
            *s = cx.catalog.types.shown(s);
        }
    }
}

/// The rows of a system table.
pub(crate) fn rows(cx: &Context, table: &Table) -> Result<Vec<Row>> {
    let Some(system) = tables().iter().find(|t| t.name == table.name) else {
        return Err(DovetailError::sql("XX000", "unknown system table"));
    };
    let mut out = Rows { table, rows: fixed_rows(cx, system)? };
    match system.name.split_once('.') {
        Some(("information_schema", name)) => information_schema(cx, name, &mut out),
        Some((_, name)) => pg_catalog(cx, name, &mut out)?,
        None => {}
    }
    out.rows.iter_mut().flatten().for_each(|value| show_types(cx, value));
    Ok(out.rows)
}

fn schema_of(cx: &Context, name: &str) -> (i64, Value, Value) {
    let (schema, short) = split_name(name);
    (schema_oid(cx, schema).unwrap_or(0), text(schema), text(short))
}

fn user_tables<'c>(cx: &'c Context) -> impl Iterator<Item = &'c Arc<TableEntry>> {
    cx.catalog.tables.values().filter(|t| is_shown(cx, t.name()))
}

fn triggers_of<'c>(cx: &'c Context, table: &TableEntry) -> impl Iterator<Item = &'c Arc<Trigger>> {
    let id = table.id;
    cx.catalog.triggers.range((id, String::new())..).take_while(move |((t, _), _)| *t == id).map(|(_, t)| t)
}

/// NOT NULL constraints have names since PostgreSQL 18.
fn not_null_name(table: &TableEntry, column: usize) -> String {
    format!("{}_{}_not_null", split_name(table.name()).1, table.schema.columns[column].name)
}

fn pg_catalog(cx: &Context, name: &str, out: &mut Rows) -> Result<()> {
    let int = |n: i64| Value::Int64(n);
    let yes = Value::Bool(true);
    let owner = || text(&cx.session.user);
    match name {
        "pg_namespace" => {
            for (name, oid) in schemas(cx) {
                let user = &cx.session.user;
                let rights = match oid {
                    PUBLIC => Some(["pg_database_owner=UC/pg_database_owner".into(), "=U/pg_database_owner".into()]),
                    PG_CATALOG | INFORMATION_SCHEMA => Some([format!("{user}=UC/{user}"), format!("=U/{user}")]),
                    _ => None,
                };
                let rights = rights.map_or(Value::Null, |r| Array::from_items(r.into_iter().map(Value::Text).collect()).into_value());
                let owner = if oid == PUBLIC { DATABASE_OWNER } else { OWNER };
                out.add(&[("oid", int(oid)), ("nspname", text(name)), ("nspowner", int(owner)), ("nspacl", rights)]);
            }
        }
        "pg_class" => {
            for item in objects(cx) {
                let (schema, _, short) = schema_of(cx, &item.name);
                let mut row = vec![
                    ("oid", int(item.oid)),
                    ("relname", short),
                    ("relnamespace", int(schema)),
                    ("relowner", int(OWNER)),
                    ("relispopulated", yes.clone()),
                    ("relreplident", text("n")),
                    ("relpersistence", text(if crate::session::is_temporary(&item.name) { "t" } else { "p" })),
                    ("relfilenode", int(item.oid)),
                ];
                match item.object {
                    Object::Table(t) => {
                        let checks = t.constraints.iter().filter(|c| matches!(c.kind, ConstraintKind::Check(_))).count();
                        row.extend([
                            ("relkind", text("r")),
                            ("reltype", int(row_type(item.oid))),
                            ("relam", int(2)),
                            ("relnatts", int(t.columns.len() as i64)),
                            ("reltuples", Value::Float64(live_rows(t) as f64)),
                            ("relhasindex", Value::Bool(t.key.is_some() || !t.indexes.is_empty())),
                            ("relchecks", int(checks as i64)),
                            ("relhastriggers", Value::Bool(has_triggers(cx, t))),
                            ("relreplident", text("d")),
                        ]);
                        if let Some(own) = &t.materialized {
                            row.extend([("relkind", text("m")), ("relispopulated", Value::Bool(own.populated)), ("relhasrules", yes.clone())]);
                        }
                    }
                    Object::Index(t, index) => {
                        let gin = index.is_some_and(|i| matches!(i.kind, JsonIndexKind::Gin));
                        let count = index.map_or(1, |i| i.columns().len() + i.include.len());
                        row.extend([
                            ("relkind", text("i")),
                            ("relam", int(if gin { 2742 } else { 403 })),
                            ("relnatts", int(count as i64)),
                            ("reltuples", Value::Float64(live_rows(t) as f64)),
                        ]);
                    }
                    Object::View(v) => {
                        row.extend([("relkind", text("v")), ("reltype", int(row_type(item.oid))), ("relnatts", int(v.columns.len() as i64)), ("relhasrules", yes.clone())]);
                        if let Some(check) = v.check {
                            let option = if check == CheckOption::Local { "check_option=local" } else { "check_option=cascaded" };
                            row.push(("reloptions", Array::from_items(vec![text(option)]).into_value()));
                        }
                    }
                    Object::Sequence(_) => row.extend([("relkind", text("S")), ("relnatts", int(3)), ("reltuples", Value::Float64(1.0))]),
                    Object::System(s) => {
                        row.extend([("relkind", text(s.kind)), ("relnatts", int(s.table.columns.len() as i64))]);
                    }
                }
                out.add(&row);
            }
        }
        "pg_type" => {
            // The rows of `integer` and its array say the most.
            let rows = |oid: &str| out.rows.iter().find(|r| r[0] == Value::Int64(oid.parse().unwrap_or(0))).cloned();
            let (Some(scalar), Some(array)) = (rows("23"), rows("1007")) else { return Ok(()) };
            let function = |name: &str| int(functions(name).first().copied().unwrap_or(0));
            let mut own = vec![];
            for item in objects(cx).into_iter().filter(|item| matches!(item.object, Object::Table(_) | Object::View(_))) {
                let (schema, _, name) = schema_of(cx, &item.name);
                let oid = row_type(item.oid);
                let array = array_name(split_name(&item.name).1);
                let one = vec![
                    ("oid", int(oid)),
                    ("typname", name),
                    ("typnamespace", int(schema)),
                    ("typlen", int(-1)),
                    ("typbyval", Value::Bool(false)),
                    ("typtype", text("c")),
                    ("typcategory", text("C")),
                    ("typrelid", int(item.oid)),
                    ("typarray", int(oid + 1)),
                    ("typinput", function("record_in")),
                    ("typoutput", function("record_out")),
                    ("typreceive", function("record_recv")),
                    ("typsend", function("record_send")),
                    ("typalign", text("d")),
                    ("typstorage", text("x")),
                ];
                let list = vec![
                    ("oid", int(oid + 1)),
                    ("typname", text(array)),
                    ("typnamespace", int(schema)),
                    ("typelem", int(oid)),
                    ("typalign", text("d")),
                ];
                own.push((one, list));
            }
            for ty in cx.catalog.types.iter() {
                let schema = int(schema_of(cx, &ty.name).0);
                let (oid, array_oid) = (int(ty.oid as i64), int(ty.array_oid as i64));
                let one = vec![
                    ("oid", oid.clone()),
                    ("typname", text(ty.short_name())),
                    ("typnamespace", schema.clone()),
                    ("typtype", text("e")),
                    ("typcategory", text("E")),
                    ("typarray", array_oid.clone()),
                    ("typinput", function("enum_in")),
                    ("typoutput", function("enum_out")),
                    ("typreceive", function("enum_recv")),
                    ("typsend", function("enum_send")),
                ];
                let list = vec![("oid", array_oid), ("typname", text(array_name(ty.short_name()))), ("typnamespace", schema), ("typelem", oid)];
                own.push((one, list));
            }
            for (one, list) in own {
                for (template, values) in [(&scalar, one), (&array, list)] {
                    let mut row = template.clone();
                    for (name, value) in values {
                        if let Some(at) = out.table.columns.iter().position(|c| c.name == name) {
                            row[at] = value;
                        }
                    }
                    out.rows.push(row);
                }
            }
        }
        "pg_enum" => {
            for ty in cx.catalog.types.iter() {
                for (i, (number, label)) in ty.labels.iter().enumerate() {
                    out.add(&[
                        ("oid", int(label_oid(ty, i))),
                        ("enumtypid", int(ty.oid as i64)),
                        ("enumsortorder", Value::Float64((*number as f64 / LABEL_STEP as f64) as f32 as f64)),
                        ("enumlabel", text(label)),
                    ]);
                }
            }
        }
        "pg_attribute" => {
            for item in objects(cx) {
                let mut add = |i: usize, name: &str, ty: &SqlType, more: &[(&str, Value)]| {
                    let (length, by_value, align, storage) = type_layout(ty);
                    let mut row = vec![
                        ("attrelid", int(item.oid)),
                        ("attname", text(name)),
                        ("atttypid", int(ty.oid() as i64)),
                        ("attlen", int(length)),
                        ("attnum", int(i as i64 + 1)),
                        ("atttypmod", int(ty.typmod() as i64)),
                        ("attndims", int(matches!(ty, SqlType::Array(_)) as i64)),
                        ("attbyval", Value::Bool(by_value)),
                        ("attalign", text(align)),
                        ("attstorage", text(storage)),
                        ("attislocal", Value::Bool(true)),
                        ("attcollation", int(collation(ty))),
                    ];
                    row.extend(more.iter().cloned());
                    out.add(&row);
                };
                let has_system_columns = match item.object {
                    Object::Table(_) | Object::Sequence(_) => true,
                    Object::System(s) => s.kind == "r",
                    _ => false,
                };
                if has_system_columns {
                    // The number of the column, its type, the length of that and its alignment
                    let hidden = [("tableoid", 26, 4, "i"), ("cmax", 29, 4, "i"), ("xmax", 28, 4, "i"), ("cmin", 29, 4, "i"), ("xmin", 28, 4, "i"), ("ctid", 27, 6, "s")];
                    for (i, (name, ty, length, align)) in hidden.into_iter().enumerate() {
                        add(0, name, &SqlType::Oid, &[
                            ("attnum", int(i as i64 - 6)),
                            ("atttypid", int(ty)),
                            ("attlen", int(length)),
                            ("attalign", text(align)),
                            ("attbyval", Value::Bool(length == 4)),
                            ("attnotnull", Value::Bool(true)),
                        ]);
                    }
                }
                match item.object {
                    Object::Table(t) => {
                        for (i, (c, own)) in t.schema.columns.iter().zip(&t.columns).enumerate() {
                            let has_default = own.identity.is_none() && (own.default.is_some() || own.generated.is_some());
                            add(i, &c.name, &own.ty, &[
                                ("attnotnull", Value::Bool(!c.nullable)),
                                ("atthasdef", Value::Bool(has_default)),
                                ("attidentity", text(own.identity.map_or("", |always| if always { "a" } else { "d" }))),
                                ("attgenerated", text(if own.generated.is_some() { "s" } else { "" })),
                            ]);
                        }
                    }
                    Object::Index(t, index) => {
                        let key = |c: usize| (t.schema.columns[c].name.clone(), t.columns[c].ty.clone());
                        let columns = index.map_or_else(|| t.key.into_iter().map(key).collect(), |i| definitions::index_columns(t, i));
                        for (i, (name, ty)) in columns.iter().enumerate() {
                            add(i, name, ty, &[]);
                        }
                    }
                    Object::View(v) => {
                        view_columns(cx, v).iter().enumerate().for_each(|(i, (name, ty))| add(i, name, ty, &[]));
                    }
                    Object::Sequence(_) => {
                        for (i, (name, ty)) in [("last_value", SqlType::Int8), ("log_cnt", SqlType::Int8), ("is_called", SqlType::Bool)].iter().enumerate() {
                            add(i, name, ty, &[("attnotnull", Value::Bool(true))]);
                        }
                    }
                    Object::System(s) => {
                        for (i, c) in s.table.columns.iter().enumerate() {
                            add(i, &c.name, &c.ty, &[("attnotnull", Value::Bool(!c.nullable))]);
                        }
                    }
                }
            }
        }
        "pg_index" => {
            for t in user_tables(cx) {
                for item in indexes_of(t) {
                    let Object::Index(_, index) = item.object else { continue };
                    let columns = index.map_or_else(|| t.key.into_iter().collect(), |i| i.columns());
                    let short = split_name(&item.name).1;
                    let kind = index.map_or(&JsonIndexKind::ScalarBTree, |i| &i.kind);
                    let is_path = matches!(kind, JsonIndexKind::PathExpression { .. });
                    let is_expression = |c: usize| is_path || c >= EXPRESSION;
                    let include = index.map_or(&[][..], |i| &i.include);
                    let type_of = |c: usize| match index.and_then(|i| i.expression(c)) {
                        Some(e) => &e.ty,
                        None if is_path => &SqlType::Text,
                        None => &t.columns[c].ty,
                    };
                    let shown = |c: &usize| {
                        let index = index.filter(|_| is_expression(*c))?;
                        match index.expression(*c) {
                            Some(e) => Some(definitions::expression(&e.sql, t)),
                            None => Some(definitions::index_column(t, index, *c, true)),
                        }
                    };
                    let expressions: Vec<String> = columns.iter().filter_map(shown).collect();
                    let nulls = index.is_some_and(|i| i.nulls_not_distinct);
                    let is_unique = index.is_none_or(|i| i.unique);
                    let predicate = index.and_then(|i| i.predicate.as_ref());
                    out.add(&[
                        ("indexrelid", int(item.oid)),
                        ("indrelid", int(t.oid())),
                        ("indnatts", int((columns.len() + include.len()) as i64)),
                        ("indnkeyatts", int(columns.len() as i64)),
                        ("indisunique", Value::Bool(is_unique)),
                        ("indnullsnotdistinct", Value::Bool(nulls)),
                        ("indisprimary", Value::Bool(t.primary_key().is_some_and(|(c, _)| c.name == short))),
                        ("indimmediate", Value::Bool(index.is_none_or(|i| !i.is_deferrable))),
                        ("indisvalid", yes.clone()),
                        ("indisready", yes.clone()),
                        ("indislive", yes.clone()),
                        ("indkey", numbers(columns.iter().map(|c| if is_expression(*c) { 0 } else { *c as i64 + 1 }).chain(include.iter().map(|c| *c as i64 + 1)), 0)),
                        ("indcollation", numbers(columns.iter().map(|c| collation(type_of(*c))), 0)),
                        ("indclass", numbers(columns.iter().map(|c| operator_class(type_of(*c), kind)), 0)),
                        ("indoption", numbers((0..columns.len()).map(|i| index.and_then(|index| index.orders.get(i)).map_or(0, |order| *order as i64)), 0)),
                        ("indexprs", if expressions.is_empty() { Value::Null } else { text(expressions.join(", ")) }),
                        ("indpred", predicate.map_or(Value::Null, |p| text(definitions::expression(&p.sql, t)))),
                    ]);
                }
            }
        }
        "pg_constraint" => {
            for t in user_tables(cx) {
                let schema = schema_of(cx, t.name()).0;
                let start = |oid: i64, name: &str, kind: &str| {
                    vec![
                        ("oid", int(oid)),
                        ("conname", text(name)),
                        ("connamespace", int(schema)),
                        ("contype", text(kind)),
                        ("conenforced", Value::Bool(true)),
                        ("convalidated", Value::Bool(true)),
                        ("conrelid", int(t.oid())),
                        ("conislocal", Value::Bool(true)),
                    ]
                };
                let keys = |columns: &[usize]| numbers(columns.iter().map(|c| *c as i64 + 1), 1);
                for (i, c) in t.constraints.iter().enumerate() {
                    let kind = match &c.kind {
                        ConstraintKind::PrimaryKey(_) => "p",
                        ConstraintKind::Unique { .. } => "u",
                        ConstraintKind::Check(_) => "c",
                        ConstraintKind::ForeignKey(_) => "f",
                    };
                    let mut row = start(part(t, CONSTRAINTS + i as i64), &c.name, kind);
                    if kind != "f" {
                        row.extend([("confupdtype", text(" ")), ("confdeltype", text(" ")), ("confmatchtype", text(" "))]);
                    }
                    row.extend([
                        ("condeferrable", Value::Bool(c.flags.deferrable)),
                        ("condeferred", Value::Bool(c.flags.deferred)),
                        ("convalidated", Value::Bool(!c.flags.not_valid)),
                        ("connoinherit", Value::Bool(c.flags.no_inherit)),
                    ]);
                    match &c.kind {
                        ConstraintKind::PrimaryKey(columns) | ConstraintKind::Unique { columns, .. } => {
                            row.extend([("conkey", keys(columns)), ("conindid", int(index_of(t, c))), ("connoinherit", Value::Bool(true))]);
                        }
                        ConstraintKind::Check(sql) => {
                            row.extend([("conkey", keys(&used_columns(t, sql))), ("conbin", text(definitions::expression(sql, t)))]);
                        }
                        ConstraintKind::ForeignKey(key) => {
                            let Some(other) = cx.catalog.table_with_id(key.table) else { continue };
                            let index = referenced_index(other, &key.ref_columns).map_or(0, |c| index_of(other, c));
                            row.extend([
                                ("conkey", keys(&key.columns)),
                                ("confkey", keys(&key.ref_columns)),
                                ("confrelid", int(other.oid())),
                                ("conindid", int(index)),
                                ("confupdtype", text(action_code(key.on_update))),
                                ("confdeltype", text(action_code(key.on_delete))),
                                ("confmatchtype", text("s")),
                                ("connoinherit", Value::Bool(true)),
                            ]);
                        }
                    }
                    out.add(&row);
                }
                for (i, _) in t.schema.columns.iter().enumerate().filter(|(_, c)| !c.nullable) {
                    let mut row = start(part(t, NOT_NULLS + i as i64), &not_null_name(t, i), "n");
                    row.extend([("conkey", keys(&[i])), ("confupdtype", text(" ")), ("confdeltype", text(" ")), ("confmatchtype", text(" "))]);
                    out.add(&row);
                }
            }
        }
        "pg_attrdef" => {
            for t in user_tables(cx) {
                for (i, c) in t.columns.iter().enumerate() {
                    if let Some(definition) = shown_default(t, i) {
                        debug_assert!(c.identity.is_none());
                        out.add(&[
                            ("oid", int(part(t, DEFAULTS + i as i64))),
                            ("adrelid", int(t.oid())),
                            ("adnum", int(i as i64 + 1)),
                            ("adbin", text(definition)),
                        ]);
                    }
                }
            }
        }
        "pg_description" => {
            let known = [(PG_CATALOG, "system catalog schema"), (PUBLIC, "standard public schema"), (PG_TOAST, "reserved schema for TOAST tables")];
            for (oid, comment) in known.iter().filter(|(oid, _)| !cx.catalog.comments.contains_key(&(*oid, 0))) {
                out.add(&[("objoid", int(*oid)), ("classoid", int(PG_NAMESPACE)), ("description", text(*comment))]);
            }
            for ((oid, column), comment) in &cx.catalog.comments {
                let class = match () {
                    _ if schema_name(cx, *oid).is_some() => PG_NAMESPACE,
                    _ if cx.catalog.types.with_oid(*oid as i32).is_some() => PG_TYPE,
                    _ => PG_CLASS,
                };
                out.add(&[("objoid", int(*oid)), ("classoid", int(class)), ("objsubid", int(*column)), ("description", text(comment))]);
            }
        }
        "pg_depend" => {
            for sequence in cx.catalog.sequences.values() {
                let Some((id, column)) = sequence.owner else { continue };
                let Some(t) = cx.catalog.table_with_id(id) else { continue };
                let identity = t.columns[column].identity.is_some();
                out.add(&[
                    ("classid", int(PG_CLASS)),
                    ("objid", int(sequence.oid())),
                    ("refclassid", int(PG_CLASS)),
                    ("refobjid", int(t.oid())),
                    ("refobjsubid", int(column as i64 + 1)),
                    ("deptype", text(if identity { "i" } else { "a" })),
                ]);
                if !identity {
                    out.add(&[
                        ("classid", int(PG_ATTRDEF)),
                        ("objid", int(part(t, DEFAULTS + column as i64))),
                        ("refclassid", int(PG_CLASS)),
                        ("refobjid", int(sequence.oid())),
                        ("deptype", text("n")),
                    ]);
                }
            }
            for t in user_tables(cx) {
                for (i, c) in t.constraints.iter().enumerate() {
                    if let ConstraintKind::PrimaryKey(_) | ConstraintKind::Unique { .. } = c.kind {
                        out.add(&[
                            ("classid", int(PG_CLASS)),
                            ("objid", int(index_of(t, c))),
                            ("refclassid", int(PG_CONSTRAINT)),
                            ("refobjid", int(part(t, CONSTRAINTS + i as i64))),
                            ("deptype", text("i")),
                        ]);
                    }
                }
            }
        }
        "pg_sequence" => {
            for s in cx.catalog.sequences.values().filter(|s| is_shown(cx, &s.name)) {
                out.add(&[
                    ("seqrelid", int(s.oid())),
                    ("seqtypid", int(s.ty.oid() as i64)),
                    ("seqstart", int(s.start)),
                    ("seqincrement", int(s.increment)),
                    ("seqmax", int(s.max)),
                    ("seqmin", int(s.min)),
                    ("seqcache", int(1)),
                    ("seqcycle", Value::Bool(s.cycle)),
                ]);
            }
        }
        "pg_sequences" => {
            for s in cx.catalog.sequences.values().filter(|s| is_shown(cx, &s.name)) {
                let (_, schema, short) = schema_of(cx, &s.name);
                let at = *s.state.lock().unwrap();
                out.add(&[
                    ("schemaname", schema),
                    ("sequencename", short),
                    ("sequenceowner", owner()),
                    ("data_type", int(s.ty.oid() as i64)),
                    ("start_value", int(s.start)),
                    ("min_value", int(s.min)),
                    ("max_value", int(s.max)),
                    ("increment_by", int(s.increment)),
                    ("cycle", Value::Bool(s.cycle)),
                    ("cache_size", int(1)),
                    ("last_value", if at.is_called { int(at.last) } else { Value::Null }),
                ]);
            }
        }
        "pg_trigger" => {
            for t in user_tables(cx) {
                for trigger in triggers_of(cx, t) {
                    let bit = |event: &TriggerEvent| match event {
                        TriggerEvent::Insert => 4,
                        TriggerEvent::Delete => 8,
                        TriggerEvent::Update => 16,
                    };
                    let event: i64 = trigger.events.iter().map(bit).sum();
                    let before = if trigger.timing == TriggerTiming::Before { 2 } else { 0 };
                    out.add(&[
                        ("oid", int(FIRST_OID + trigger.id as i64)),
                        ("tgrelid", int(t.oid())),
                        ("tgname", text(&trigger.name)),
                        ("tgtype", int(1 + event + before)),
                        ("tgenabled", text((trigger.firing as u8 as char).to_string())),
                        ("tgqual", trigger.condition.as_ref().map_or(Value::Null, text)),
                    ]);
                }
            }
        }
        "pg_rewrite" => {
            for v in cx.catalog.all_views() {
                let oid = FIRST_OID + v.id as i64;
                out.add(&[
                    ("oid", int(PARTS * 2 + v.id as i64)),
                    ("rulename", text("_RETURN")),
                    ("ev_class", int(oid)),
                    ("ev_type", text("1")),
                    ("ev_enabled", text("O")),
                    ("is_instead", yes.clone()),
                ]);
            }
        }
        "pg_database" => {
            let own = &cx.session.database;
            let mut names = cx.session.others.as_ref().map_or(vec![], |others| others());
            names.retain(|name| name != own);
            for (number, name) in std::iter::once(own).chain(&names).enumerate() {
                out.add(&[
                    ("oid", int(DATABASE + number as i64)),
                    ("datname", text(name)),
                    ("datdba", int(OWNER)),
                    ("encoding", int(6)),
                    ("datlocprovider", text("c")),
                    ("datallowconn", yes.clone()),
                    ("datconnlimit", int(-1)),
                    ("dattablespace", int(1663)),
                    ("datcollate", text("C")),
                    ("datctype", text("C")),
                ]);
            }
        }
        "pg_authid" | "pg_roles" => {
            for (oid, role) in std::iter::once((OWNER, &cx.session.user[..])).chain(ROLES) {
                let all = Value::Bool(oid == OWNER);
                out.add(&[
                    ("oid", int(oid)),
                    ("rolname", text(role)),
                    ("rolsuper", all.clone()),
                    ("rolinherit", yes.clone()),
                    ("rolcreaterole", all.clone()),
                    ("rolcreatedb", all.clone()),
                    ("rolcanlogin", all.clone()),
                    ("rolreplication", all.clone()),
                    ("rolbypassrls", all),
                    ("rolconnlimit", int(-1)),
                    ("rolpassword", if name == "pg_roles" { text("********") } else { Value::Null }),
                ]);
            }
        }
        "pg_extension" => {
            for (name, schema) in &cx.catalog.extensions {
                let at = EXTENSIONS.iter().position(|e| e.0 == name).unwrap_or(0);
                out.add(&[
                    ("oid", int(PARTS * 3 + at as i64)),
                    ("extname", text(name)),
                    ("extowner", int(OWNER)),
                    ("extnamespace", int(schema_oid(cx, schema).unwrap_or(PUBLIC))),
                    ("extrelocatable", yes.clone()),
                    ("extversion", text(EXTENSIONS[at].1)),
                ]);
            }
        }
        "pg_available_extensions" => {
            for (name, version, comment) in EXTENSIONS {
                let installed = if cx.catalog.extensions.contains_key(name) { text(version) } else { Value::Null };
                out.add(&[("name", text(name)), ("default_version", text(version)), ("installed_version", installed), ("comment", text(comment))]);
            }
        }
        "pg_user" | "pg_shadow" => out.add(&[
            ("usename", owner()),
            ("usesysid", int(OWNER)),
            ("usecreatedb", yes.clone()),
            ("usesuper", yes.clone()),
            ("userepl", yes.clone()),
            ("usebypassrls", yes),
            ("passwd", if name == "pg_user" { text("********") } else { Value::Null }),
        ]),
        "pg_tables" => {
            for item in objects(cx) {
                let (_, schema, short) = schema_of(cx, &item.name);
                let (indexes, triggers) = match item.object {
                    Object::Table(t) if t.materialized.is_some() => continue,
                    Object::Table(t) => (t.key.is_some() || !t.indexes.is_empty(), has_triggers(cx, t)),
                    Object::System(s) if s.kind == "r" => (false, false),
                    _ => continue,
                };
                out.add(&[
                    ("schemaname", schema),
                    ("tablename", short),
                    ("tableowner", owner()),
                    ("hasindexes", Value::Bool(indexes)),
                    ("hasrules", Value::Bool(false)),
                    ("hastriggers", Value::Bool(triggers)),
                    ("rowsecurity", Value::Bool(false)),
                ]);
            }
        }
        "pg_views" => {
            for v in cx.catalog.views.values().filter(|v| is_shown(cx, &v.name)) {
                let (_, schema, short) = schema_of(cx, &v.name);
                out.add(&[("schemaname", schema), ("viewname", short), ("viewowner", owner()), ("definition", text(view_text(v)))]);
            }
        }
        "pg_matviews" => {
            for t in user_tables(cx) {
                let (Some(view), Some(own)) = (t.as_view(), &t.materialized) else { continue };
                let (_, schema, short) = schema_of(cx, t.name());
                out.add(&[
                    ("schemaname", schema),
                    ("matviewname", short),
                    ("matviewowner", owner()),
                    ("hasindexes", Value::Bool(!t.indexes.is_empty())),
                    ("ispopulated", Value::Bool(own.populated)),
                    ("definition", text(view_text(&view))),
                ]);
            }
        }
        "pg_indexes" => {
            for t in user_tables(cx) {
                let (_, schema, table) = schema_of(cx, t.name());
                for item in indexes_of(t) {
                    let Object::Index(_, index) = item.object else { continue };
                    let short = split_name(&item.name).1;
                    out.add(&[
                        ("schemaname", schema.clone()),
                        ("tablename", table.clone()),
                        ("indexname", text(short)),
                        ("indexdef", text(definitions::index(t, &definitions::full(t.name()), short, index, false))),
                    ]);
                }
            }
        }
        "pg_settings" => {
            for (name, value) in cx.session.settings() {
                out.add(&[
                    ("name", text(&name)),
                    ("setting", text(&value)),
                    ("category", text("Settings")),
                    ("context", text("user")),
                    ("vartype", text("string")),
                    ("source", text("default")),
                    ("boot_val", text(&value)),
                    ("reset_val", text(&value)),
                    ("pending_restart", Value::Bool(false)),
                ]);
            }
        }
        "pg_stat_activity" => {
            let all = cx.db.activities.all();
            for (id, own) in &all {
                let doing = own.doing();
                out.add(&[
                    ("datid", int(DATABASE)),
                    ("datname", text(&own.database)),
                    ("pid", int(*id as i64)),
                    ("usesysid", int(OWNER)),
                    ("usename", text(&own.user)),
                    ("application_name", text(&own.application)),
                    ("backend_start", Value::TimestampTz(own.start)),
                    ("query_start", doing.query_start.map_or(Value::Null, Value::TimestampTz)),
                    ("state_change", Value::TimestampTz(doing.state_change)),
                    ("state", text(doing.state)),
                    ("query", text(doing.query)),
                    ("backend_type", text("client backend")),
                ]);
            }
            if !all.iter().any(|(id, _)| *id == cx.session.id) {
                out.add(&[
            ("datid", int(DATABASE)),
            ("datname", text(&cx.session.database)),
            ("pid", int(cx.session.id as i64)),
            ("usesysid", int(OWNER)),
            ("usename", owner()),
            ("application_name", text(cx.session.setting("application_name").unwrap_or_default())),
            ("xact_start", Value::TimestampTz(cx.now)),
            ("state", text("active")),
            ("backend_type", text("client backend")),
                ]);
            }
        }
        "pg_stat_user_tables" | "pg_stat_all_tables" => {
            for t in user_tables(cx) {
                let (_, schema, short) = schema_of(cx, t.name());
                out.add(&[("relid", int(t.oid())), ("schemaname", schema), ("relname", short), ("n_live_tup", int(live_rows(t)))]);
            }
        }
        "pg_stat_user_indexes" | "pg_stat_all_indexes" => {
            for t in user_tables(cx) {
                let (_, schema, table) = schema_of(cx, t.name());
                for item in indexes_of(t) {
                    out.add(&[
                        ("relid", int(t.oid())),
                        ("indexrelid", int(item.oid)),
                        ("schemaname", schema.clone()),
                        ("relname", table.clone()),
                        ("indexrelname", text(split_name(&item.name).1)),
                    ]);
                }
            }
        }
        "pg_stat_database" => out.add(&[("datid", int(DATABASE)), ("datname", text(&cx.session.database))]),
        "pg_timezone_names" => {
            for name in timezone::names() {
                let Some(zone) = Zone::named(name) else { continue };
                let clock = zone.at(cx.now().div_euclid(1_000_000));
                out.add(&[
                    ("name", text(name)),
                    ("abbrev", text(&clock.abbreviation)),
                    ("utc_offset", Value::Interval(Interval { months: 0, days: 0, micros: clock.offset * 1_000_000 })),
                    ("is_dst", Value::Bool(clock.summer)),
                ]);
            }
        }
        _ => {}
    }
    Ok(())
}

/// PostgreSQL keeps foreign keys with triggers of both tables.
fn has_triggers(cx: &Context, table: &TableEntry) -> bool {
    triggers_of(cx, table).next().is_some()
        || table.foreign_keys().next().is_some()
        || cx.catalog.tables.values().any(|t| t.foreign_keys().any(|(_, key)| key.table == table.id))
}

pub(crate) fn role_name(cx: &Context, oid: i64) -> Option<String> {
    match oid {
        OWNER => Some(cx.session.user.clone()),
        _ => ROLES.iter().find(|r| r.0 == oid).map(|r| r.1.to_owned()),
    }
}

pub(crate) fn role_oid(cx: &Context, name: &str) -> Option<i64> {
    match name == cx.session.user {
        true => Some(OWNER),
        false => ROLES.iter().find(|r| r.1 == name).map(|r| r.0),
    }
}

/// The name of a table for `\\d`, without its schema if the search path finds it.
fn found_name(cx: &Context, table: &TableEntry) -> String {
    let short = split_name(table.name()).1;
    match relation_oid(cx, short) == Some(table.oid()) {
        true => crate::catalog::quote_name(short),
        false => definitions::full(table.name()),
    }
}

fn view_text(view: &View) -> String {
    format!(" {};", view.sql.trim().trim_end_matches(';'))
}

/// Length, if it is passed by value, alignment and storage of a type, from `pg_type`.
fn type_layout(ty: &SqlType) -> (i64, bool, &'static str, &'static str) {
    static TYPES: OnceLock<HashMap<i32, (i64, bool, &'static str, &'static str)>> = OnceLock::new();
    let types = TYPES.get_or_init(|| {
        let Some(table) = tables().iter().find(|t| t.name == "pg_catalog.pg_type") else { return HashMap::new() };
        let at = |name: &str| table.table.columns.iter().position(|c| c.name == name).unwrap_or(0);
        let (length, by_value, align, storage) = (at("typlen"), at("typbyval"), at("typalign"), at("typstorage"));
        let layout = |r: &Vec<&'static str>| (r[length].parse().unwrap_or(-1), r[by_value] == "t", r[align], r[storage]);
        table.fixed.iter().filter_map(|r| Some((r[0].parse().ok()?, layout(r)))).collect()
    });
    let oid = match ty {
        SqlType::Enum(_) => 23,
        SqlType::Array(item) if item.enumeration().is_some() => 1007,
        ty => ty.oid(),
    };
    types.get(&oid).copied().unwrap_or((-1, false, "i", "x"))
}

/// The columns that an expression uses.
fn used_columns(table: &TableEntry, sql: &str) -> Vec<usize> {
    let Ok(e) = dovetail_sql::parse_expr_sql(sql) else { return vec![] };
    (0..table.columns.len()).filter(|c| e.uses_column(&table.schema.columns[*c].name)).collect()
}

/// The default of a column or how it is generated, as `pg_attrdef` has it. The sequence of an identity
/// column is not a default.
fn shown_default(table: &TableEntry, column: usize) -> Option<String> {
    let c = &table.columns[column];
    match (&c.generated, &c.default, c.identity) {
        (Some(sql), _, _) => Some(definitions::expression(sql, table)),
        (None, Some(sql), None) => Some(definitions::default(sql, &c.ty)),
        _ => None,
    }
}

fn information_schema(cx: &Context, name: &str, out: &mut Rows) {
    let int = |n: i64| Value::Int64(n);
    let database = text(&cx.session.database);
    let owner = text(&cx.session.user);
    // The name of an object in the three columns that start like this.
    let place = |prefix: &str, name: &str| -> [(String, Value); 3] {
        let (_, schema, short) = schema_of(cx, name);
        [(format!("{prefix}_catalog"), database.clone()), (format!("{prefix}_schema"), schema), (format!("{prefix}_name"), short)]
    };
    let add = |out: &mut Rows, places: &[[(String, Value); 3]], more: Vec<(&str, Value)>| {
        let mut row: Vec<(&str, Value)> = places.iter().flatten().map(|(n, v)| (&n[..], v.clone())).collect();
        row.extend(more);
        out.add(&row);
    };
    // A constraint is in the schema of its table.
    let named = |table: &TableEntry, constraint: &str| full_name(split_name(table.name()).0, constraint);
    match name {
        "information_schema_catalog_name" => out.add(&[("catalog_name", database)]),
        "schemata" => {
            for (name, _) in schemas(cx) {
                out.add(&[("catalog_name", database.clone()), ("schema_name", text(name)), ("schema_owner", owner.clone())]);
            }
        }
        "enabled_roles" => out.add(&[("role_name", owner)]),
        "tables" => {
            for item in objects(cx) {
                let (kind, writable) = match item.object {
                    // The standard does not know them.
                    Object::Table(t) if t.materialized.is_some() => continue,
                    Object::Table(t) if t.temporary => ("LOCAL TEMPORARY", true),
                    Object::Table(_) => ("BASE TABLE", true),
                    Object::View(v) => ("VIEW", updatable_columns(cx, v).is_some_and(|c| c.contains(&true))),
                    Object::System(s) if s.kind == "r" => ("BASE TABLE", true),
                    Object::System(_) => ("VIEW", false),
                    _ => continue,
                };
                add(out, &[place("table", &item.name)], vec![
                    ("table_type", text(kind)),
                    ("is_insertable_into", yes_no(writable)),
                    ("is_typed", yes_no(false)),
                ]);
            }
        }
        "views" => {
            for v in cx.catalog.views.values().filter(|v| is_shown(cx, &v.name)) {
                let is_updatable = updatable_columns(cx, v).is_some_and(|c| c.contains(&true));
                let check = match v.check {
                    Some(CheckOption::Local) => "LOCAL",
                    Some(CheckOption::Cascaded) => "CASCADED",
                    None => "NONE",
                };
                add(out, &[place("table", &v.name)], vec![
                    ("view_definition", text(view_text(v))),
                    ("check_option", text(check)),
                    ("is_updatable", yes_no(is_updatable)),
                    ("is_insertable_into", yes_no(is_updatable)),
                    ("is_trigger_updatable", yes_no(false)),
                    ("is_trigger_deletable", yes_no(false)),
                    ("is_trigger_insertable_into", yes_no(false)),
                ]);
            }
        }
        "columns" => {
            for item in objects(cx) {
                let mut column = |i: usize, name: &str, ty: &SqlType, nullable: bool, more: Vec<(&str, Value)>| {
                    let kind = match ty {
                        SqlType::Enum(_) => "USER-DEFINED".to_owned(),
                        ty if ty.item().is_some() => "ARRAY".to_owned(),
                        ty => ty.base().to_string(),
                    };
                    let type_schema = ty.enumeration().map_or("pg_catalog", |own| split_name(&own.name).0);
                    let mut row = vec![
                        ("column_name", text(name)),
                        ("ordinal_position", int(i as i64 + 1)),
                        ("is_nullable", yes_no(nullable)),
                        ("data_type", text(kind)),
                        ("udt_catalog", text(&cx.session.database)),
                        ("udt_schema", text(type_schema)),
                        ("udt_name", text(internal_name(ty))),
                        ("dtd_identifier", text((i + 1).to_string())),
                        ("is_self_referencing", yes_no(false)),
                        ("is_identity", yes_no(false)),
                        ("identity_cycle", yes_no(false)),
                        ("is_generated", text("NEVER")),
                        ("is_updatable", yes_no(matches!(item.object, Object::Table(_)))),
                    ];
                    row.extend(type_details(ty));
                    row.extend(more);
                    add(out, &[place("table", &item.name)], row);
                };
                match item.object {
                    Object::Table(t) if t.materialized.is_some() => {}
                    Object::Table(t) => {
                        for (i, (c, own)) in t.schema.columns.iter().zip(&t.columns).enumerate() {
                            let mut more = vec![];
                            if own.generated.is_some() {
                                more.push(("is_generated", text("ALWAYS")));
                                more.push(("generation_expression", shown_default(t, i).map_or(Value::Null, Value::Text)));
                            } else if let Some(default) = shown_default(t, i) {
                                more.push(("column_default", text(default)));
                            }
                            let sequence = cx.catalog.sequences.values().find(|s| s.owner == Some((t.id, i)));
                            if let (Some(always), Some(s)) = (own.identity, sequence) {
                                more.extend([
                                    ("is_identity", yes_no(true)),
                                    ("identity_generation", text(if always { "ALWAYS" } else { "BY DEFAULT" })),
                                    ("identity_start", text(s.start.to_string())),
                                    ("identity_increment", text(s.increment.to_string())),
                                    ("identity_maximum", text(s.max.to_string())),
                                    ("identity_minimum", text(s.min.to_string())),
                                    ("identity_cycle", yes_no(s.cycle)),
                                ]);
                            }
                            column(i, &c.name, &own.ty, c.nullable, more);
                        }
                    }
                    Object::View(v) => {
                        let updatable = updatable_columns(cx, v).unwrap_or_default();
                        for (i, (name, ty)) in view_columns(cx, v).iter().enumerate() {
                            column(i, name, ty, true, vec![("is_updatable", yes_no(updatable.get(i) == Some(&true)))]);
                        }
                    }
                    Object::System(s) => {
                        s.table.columns.iter().enumerate().for_each(|(i, c)| column(i, &c.name, &c.ty, c.nullable, vec![]));
                    }
                    _ => {}
                }
            }
        }
        "sequences" => {
            for s in cx.catalog.sequences.values().filter(|s| is_shown(cx, &s.name)) {
                // Those of identity columns are part of the column.
                let is_identity = |(id, column): (u32, usize)| {
                    cx.catalog.table_with_id(id).is_some_and(|t| t.columns[column].identity.is_some())
                };
                if s.owner.is_some_and(is_identity) {
                    continue;
                }
                add(out, &[place("sequence", &s.name)], vec![
                    ("data_type", text(s.ty.to_string())),
                    ("numeric_precision", int(s.ty.size() as i64 * 8)),
                    ("numeric_precision_radix", int(2)),
                    ("numeric_scale", int(0)),
                    ("start_value", text(s.start.to_string())),
                    ("minimum_value", text(s.min.to_string())),
                    ("maximum_value", text(s.max.to_string())),
                    ("increment", text(s.increment.to_string())),
                    ("cycle_option", yes_no(s.cycle)),
                ]);
            }
        }
        "table_constraints" => {
            for t in user_tables(cx) {
                let mut constraint = |name: &str, kind: &str, nulls: Value, flags: ConstraintFlags| {
                    add(out, &[place("constraint", &named(t, name)), place("table", t.name())], vec![
                        ("constraint_type", text(kind)),
                        ("is_deferrable", yes_no(flags.deferrable)),
                        ("initially_deferred", yes_no(flags.deferred)),
                        ("enforced", yes_no(true)),
                        ("nulls_distinct", nulls),
                    ]);
                };
                for c in &t.constraints {
                    match &c.kind {
                        ConstraintKind::PrimaryKey(_) => constraint(&c.name, "PRIMARY KEY", Value::Null, c.flags),
                        ConstraintKind::Unique { nulls_not_distinct, .. } => constraint(&c.name, "UNIQUE", yes_no(!nulls_not_distinct), c.flags),
                        ConstraintKind::Check(_) => constraint(&c.name, "CHECK", Value::Null, c.flags),
                        ConstraintKind::ForeignKey(_) => constraint(&c.name, "FOREIGN KEY", Value::Null, c.flags),
                    }
                }
                for (i, _) in t.schema.columns.iter().enumerate().filter(|(_, c)| !c.nullable) {
                    constraint(&not_null_name(t, i), "CHECK", Value::Null, ConstraintFlags::default());
                }
            }
        }
        "check_constraints" => {
            for t in user_tables(cx) {
                for c in &t.constraints {
                    if let ConstraintKind::Check(sql) = &c.kind {
                        let clause = definitions::expression(sql, t);
                        add(out, &[place("constraint", &named(t, &c.name))], vec![("check_clause", text(clause))]);
                    }
                }
                for (i, c) in t.schema.columns.iter().enumerate().filter(|(_, c)| !c.nullable) {
                    let clause = text(format!("{} IS NOT NULL", c.name));
                    add(out, &[place("constraint", &named(t, &not_null_name(t, i)))], vec![("check_clause", clause)]);
                }
            }
        }
        "key_column_usage" => {
            for t in user_tables(cx) {
                for c in &t.constraints {
                    let (columns, foreign) = match &c.kind {
                        ConstraintKind::PrimaryKey(columns) | ConstraintKind::Unique { columns, .. } => (columns, None),
                        ConstraintKind::ForeignKey(key) => (&key.columns, Some(key)),
                        ConstraintKind::Check(_) => continue,
                    };
                    for (i, column) in columns.iter().enumerate() {
                        let position = foreign.and_then(|key| {
                            let other = cx.catalog.table_with_id(key.table)?;
                            let unique = match &referenced_index(other, &key.ref_columns)?.kind {
                                ConstraintKind::PrimaryKey(columns) | ConstraintKind::Unique { columns, .. } => columns,
                                _ => return None,
                            };
                            unique.iter().position(|u| *u == key.ref_columns[i])
                        });
                        add(out, &[place("constraint", &named(t, &c.name)), place("table", t.name())], vec![
                            ("column_name", text(&t.schema.columns[*column].name)),
                            ("ordinal_position", int(i as i64 + 1)),
                            ("position_in_unique_constraint", position.map_or(Value::Null, |p| int(p as i64 + 1))),
                        ]);
                    }
                }
            }
        }
        "constraint_column_usage" | "constraint_table_usage" => {
            let with_columns = name == "constraint_column_usage";
            for t in user_tables(cx) {
                for c in &t.constraints {
                    // For a foreign key, these are the columns of the other table.
                    let (used, columns) = match &c.kind {
                        ConstraintKind::PrimaryKey(columns) | ConstraintKind::Unique { columns, .. } => (t, columns.clone()),
                        ConstraintKind::Check(sql) => (t, used_columns(t, sql)),
                        ConstraintKind::ForeignKey(key) => match cx.catalog.table_with_id(key.table) {
                            Some(other) => (other, key.ref_columns.clone()),
                            None => continue,
                        },
                    };
                    let places = [place("table", used.name()), place("constraint", &named(t, &c.name))];
                    if with_columns {
                        for column in columns {
                            add(out, &places, vec![("column_name", text(&used.schema.columns[column].name))]);
                        }
                    } else if !matches!(c.kind, ConstraintKind::Check(_)) {
                        add(out, &places, vec![]);
                    }
                }
                for (i, column) in t.schema.columns.iter().enumerate().filter(|(_, c)| with_columns && !c.nullable) {
                    let places = [place("table", t.name()), place("constraint", &named(t, &not_null_name(t, i)))];
                    add(out, &places, vec![("column_name", text(&column.name))]);
                }
            }
        }
        "referential_constraints" => {
            for t in user_tables(cx) {
                for (name, key) in t.foreign_keys() {
                    let Some(other) = cx.catalog.table_with_id(key.table) else { continue };
                    let mut places = vec![place("constraint", &named(t, name))];
                    if let Some(unique) = referenced_index(other, &key.ref_columns) {
                        places.push(place("unique_constraint", &named(other, &unique.name)));
                    }
                    add(out, &places, vec![
                        ("match_option", text("NONE")),
                        ("update_rule", text(action_name(key.on_update))),
                        ("delete_rule", text(action_name(key.on_delete))),
                    ]);
                }
            }
        }
        "triggers" => {
            for t in user_tables(cx) {
                for (trigger, event) in triggers_of(cx, t).flat_map(|t| t.events.iter().map(move |e| (t, e))) {
                    let [(_, catalog), (_, schema), (_, table)] = place("table", t.name());
                    add(out, &[place("trigger", &named(t, &trigger.name))], vec![
                        ("event_manipulation", text(format!("{event:?}").to_ascii_uppercase())),
                        ("event_object_catalog", catalog),
                        ("event_object_schema", schema),
                        ("event_object_table", table),
                        ("action_order", int(1)),
                        ("action_condition", trigger.condition.as_ref().map_or(Value::Null, text)),
                        ("action_statement", text(format!("BEGIN {}; END", trigger.bodies.join("; ")))),
                        ("action_orientation", text("ROW")),
                        ("action_timing", text(format!("{:?}", trigger.timing).to_ascii_uppercase())),
                    ]);
                }
            }
        }
        "triggered_update_columns" => {
            for t in user_tables(cx) {
                for trigger in triggers_of(cx, t) {
                    for column in &trigger.columns {
                        let [(_, catalog), (_, schema), (_, table)] = place("table", t.name());
                        add(out, &[place("trigger", &named(t, &trigger.name))], vec![
                            ("event_object_catalog", catalog),
                            ("event_object_schema", schema),
                            ("event_object_table", table),
                            ("event_object_column", text(column)),
                        ]);
                    }
                }
            }
        }
        "table_privileges" | "role_table_grants" => {
            for item in user_objects(cx) {
                if !matches!(item.object, Object::Table(_) | Object::View(_)) {
                    continue;
                }
                for right in ["INSERT", "SELECT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER"] {
                    add(out, &[place("table", &item.name)], vec![
                        ("grantor", owner.clone()),
                        ("grantee", owner.clone()),
                        ("privilege_type", text(right)),
                        ("is_grantable", yes_no(true)),
                        ("with_hierarchy", yes_no(right == "SELECT")),
                    ]);
                }
            }
        }
        "character_sets" => out.add(&[
            ("character_set_name", text("UTF8")),
            ("character_repertoire", text("UCS")),
            ("form_of_use", text("UTF8")),
            ("default_collate_catalog", database),
            ("default_collate_schema", text("pg_catalog")),
            ("default_collate_name", text("C")),
        ]),
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------------------------

pub(crate) fn version() -> String {
    format!("PostgreSQL 18.0 (DovetailDB {}) on {}-{}", env!("CARGO_PKG_VERSION"), std::env::consts::ARCH, std::env::consts::OS)
}

pub(crate) fn call(cx: &Context, name: &str, args: &[Value]) -> Result<Value> {
    let mut result = answer(cx, name, args)?;
    if name.starts_with("pg_get_") {
        show_types(cx, &mut result);
    }
    Ok(result)
}

fn answer(cx: &Context, name: &str, args: &[Value]) -> Result<Value> {
    let int = |i: usize| match args.get(i) {
        Some(Value::Int64(n)) => *n,
        _ => 0,
    };
    let string = |i: usize| match args.get(i) {
        Some(Value::Text(s)) => &s[..],
        _ => "",
    };
    let flag = |i: usize| matches!(args.get(i), Some(Value::Bool(true)));
    let or_null = |found: Option<String>| Ok(found.map_or(Value::Null, Value::Text));
    let number = |found: Option<i64>| Ok(found.map_or(Value::Null, Value::Int64));
    let object = |oid: i64| user_objects(cx).into_iter().find(|i| i.oid == oid);
    match name {
        "nextval" => cx.nextval(cx.sequence_with_oid(int(0))?).map(Value::Int64),
        "currval" => cx.currval(cx.sequence_with_oid(int(0))?).map(Value::Int64),
        "lastval" => cx.lastval().map(Value::Int64),
        "setval" => {
            cx.setval(cx.sequence_with_oid(int(0))?, int(1), args.len() < 3 || flag(2))?;
            Ok(Value::Int64(int(1)))
        }
        "pg_get_serial_sequence" => {
            let table = parse_name(string(0))?;
            let Some(table) = cx.find_table(&table) else { return crate::session::no_relation(&table) };
            let Some(column) = table.schema.column_index(string(1)) else {
                let (column, table) = (string(1), split_name(table.name()).1);
                return Err(DovetailError::sql("42703", format!("column \"{column}\" of relation \"{table}\" does not exist")));
            };
            let sequence = cx.catalog.sequences.values().find(|s| s.owner == Some((table.id, column)));
            or_null(sequence.map(|s| definitions::full(&s.name)))
        }
        "version" => Ok(text(version())),
        "current_setting" => match cx.session.setting(string(0)) {
            Some(value) => Ok(text(value)),
            None if flag(1) => Ok(Value::Null),
            None => Err(DovetailError::sql("42704", format!("unrecognized configuration parameter \"{}\"", string(0)))),
        },
        "set_config" => {
            cx.session.set(string(0), string(1), flag(2))?;
            or_null(cx.session.setting(string(0)))
        }
        "current_user" | "session_user" => Ok(text(&cx.session.user)),
        "current_schema" => or_null(cx.creation_schema().ok()),
        "current_schemas" => {
            let known = schemas(cx);
            let mut path: Vec<Value> = if flag(0) { vec![text("pg_catalog")] } else { vec![] };
            path.extend(cx.session.search_path().into_iter().filter(|s| known.iter().any(|k| k.0 == *s)).map(Value::Text));
            Ok(Array::from_items(path).into_value())
        }
        "current_database" => Ok(text(&cx.session.database)),
        "get_current_ts_config" => {
            let name = cx.session.setting("default_text_search_config").unwrap_or_default();
            Ok(Value::Int64(Config::named(&name)?.oid()))
        }
        "pg_backend_pid" => Ok(Value::Int64(cx.session.id as i64)),
        "pg_postmaster_start_time" => Ok(Value::TimestampTz(cx.db.opened_at)),
        "txid_current" => Ok(Value::Int64(cx.txn_id() as i64)),
        "pg_cancel_backend" => Ok(Value::Bool(cx.db.activities.cancel(int(0)))),
        "pg_terminate_backend" if cx.db.activities.has(int(0)) => Err(DovetailError::unsupported("ending another session with SQL")),
        "pg_terminate_backend" => Ok(Value::Bool(false)),
        "pg_sequence_last_value" => {
            let sequence = cx.catalog.sequences.values().find(|s| s.oid() == int(0));
            Ok(sequence.map(|s| *s.state.lock().unwrap()).filter(|at| at.is_called).map_or(Value::Null, |at| Value::Int64(at.last)))
        }
        "pg_notify" => {
            let part = |i: usize| if let Some(Value::Text(s)) = args.get(i) { &s[..] } else { "" };
            cx.db.channels.add(&mut cx.session.requests.borrow_mut(), cx.session.id, part(0), part(1))?;
            Ok(text(""))
        }
        "pg_listening_channels" => Ok(Array::from_items(cx.db.channels.of(cx.session.id).into_iter().map(Value::Text).collect()).into_value()),
        "pg_notification_queue_usage" => Ok(Value::Float64(cx.db.channels.usage())),
        "pg_database_size" => Ok(Value::Int64(cx.db.pager.meta_snapshot().page_count as i64 * dovetail_storage::PAGE_SIZE as i64)),
        "pg_relation_size" | "pg_table_size" | "pg_indexes_size" | "pg_total_relation_size" => {
            let indexes = |t: &TableEntry| t.indexes.iter().try_fold(0, |sum, i| Ok::<_, DovetailError>(sum + size_of_tree(&i.tree)?));
            Ok(match object(int(0)).map(|i| i.object) {
                Some(Object::Table(t)) => Value::Int64(match name {
                    "pg_indexes_size" => indexes(t)?,
                    "pg_total_relation_size" => size_of_tree(&t.tree)? + indexes(t)?,
                    _ => size_of_tree(&t.tree)?,
                }),
                Some(Object::Index(_, Some(index))) if name != "pg_indexes_size" => Value::Int64(size_of_tree(&index.tree)?),
                None if relation_name(cx, int(0)).is_none() => Value::Null,
                _ => Value::Int64(0),
            })
        }
        "pg_get_indexdef" => or_null(object(int(0)).and_then(|item| match item.object {
            Object::Index(t, index) if int(1) == 0 => {
                let table = if flag(2) { found_name(cx, t) } else { definitions::full(t.name()) };
                Some(definitions::index(t, &table, &item.name, index, flag(2)))
            }
            // A single column
            Object::Index(t, index) => {
                let columns = index.map_or_else(|| t.key.into_iter().collect(), |i| [i.columns(), i.include.clone()].concat());
                let Some(column) = usize::try_from(int(1) - 1).ok().and_then(|i| columns.get(i)) else { return Some(String::new()) };
                Some(match index {
                    Some(index) => definitions::index_column(t, index, *column, flag(2)),
                    None => crate::catalog::quote_name(&t.schema.columns[*column].name),
                })
            }
            _ => None,
        })),
        "pg_get_constraintdef" => {
            for t in user_tables(cx) {
                for (i, c) in t.constraints.iter().enumerate() {
                    if part(t, CONSTRAINTS + i as i64) == int(0) {
                        return Ok(text(definitions::constraint(&cx.catalog, t, c, flag(1))));
                    }
                }
                let not_null = int(0) - part(t, NOT_NULLS);
                if (0..t.columns.len() as i64).contains(&not_null) {
                    let column = crate::catalog::quote_name(&t.schema.columns[not_null as usize].name);
                    return Ok(text(format!("NOT NULL {column}")));
                }
            }
            Ok(Value::Null)
        }
        "pg_get_viewdef" => {
            let oid = match args.first() {
                Some(Value::Text(name)) => cx.oid_of(&SqlType::RegClass, name)?,
                _ => int(0),
            };
            let view = cx.catalog.all_views().find(|v| FIRST_OID + v.id as i64 == oid);
            or_null(view.map(|v| view_text(&v)))
        }
        "pg_relation_is_updatable" => {
            // The bits are those of UPDATE, INSERT and DELETE.
            let events = updatable_in(cx, int(0)).map_or(0, |c| if c.contains(&true) { 4 + 8 + 16 } else { 16 });
            Ok(Value::Int64(events))
        }
        "pg_column_is_updatable" => {
            let columns = updatable_in(cx, int(0)).unwrap_or_default();
            Ok(Value::Bool(int(1).checked_sub(1).is_some_and(|i| columns.get(i as usize) == Some(&true))))
        }
        "pg_get_triggerdef" => {
            let trigger = cx.catalog.triggers.values().find(|t| FIRST_OID + t.id as i64 == int(0));
            or_null(trigger.and_then(|t| Some(definitions::trigger(cx.catalog.table_with_id(t.table)?, t))))
        }
        "to_regclass" => number(relation_oid(cx, &parse_name(string(0))?)),
        "to_regtype" | "to_regtypemod" => match dovetail_sql::parse_type_sql(string(0)).and_then(|ty| cx.known_type(&ty)) {
            _ if string(0).trim().is_empty() => Ok(Value::Null),
            Ok(ty) => number(Some(if name == "to_regtype" { ty.oid() } else { ty.typmod() } as i64)),
            Err(e) if e.sqlstate() == "42601" => Err(e),
            Err(_) => Ok(Value::Null),
        },
        "to_regproc" => number(match functions(string(0).trim())[..] {
            [oid] => Some(oid),
            _ => string(0).trim().parse::<u32>().ok().map(i64::from),
        }),
        "to_regnamespace" => number(schema_oid(cx, &parse_name(string(0))?)),
        "to_regrole" => number(role_oid(cx, &parse_name(string(0))?)),
        "pg_get_userbyid" => Ok(text(role_name(cx, int(0)).unwrap_or_else(|| format!("unknown (OID={})", int(0))))),
        "pg_get_expr" => Ok(text(if flag(2) { definitions::pretty(string(0)) } else { string(0).to_owned() })),
        "obj_description" if int(0) == PUBLIC && !cx.catalog.comments.contains_key(&(PUBLIC, 0)) => Ok(text("standard public schema")),
        "obj_description" => or_null(cx.catalog.comments.get(&(int(0), 0)).cloned()),
        "col_description" => or_null(cx.catalog.comments.get(&(int(0), int(1))).cloned()),
        "pg_input_is_valid" => {
            let ty = cx.known_type(&dovetail_sql::parse_type_sql(string(1))?)?;
            match dovetail_query::cast::parse(string(0), &ty, false, cx) {
                Ok(_) => Ok(Value::Bool(true)),
                Err(e) if e.sqlstate().starts_with("22") => Ok(Value::Bool(false)),
                Err(e) => Err(e),
            }
        }
        "pg_type_is_visible" if cx.catalog.types.with_oid(int(0) as i32).is_some() => {
            let own = cx.catalog.types.with_oid(int(0) as i32);
            let name = own.as_ref().and_then(SqlType::enumeration).map_or("", |t| &t.name[..]);
            Ok(Value::Bool(cx.resolve(split_name(name).1, &|n| cx.catalog.types.contains(n)).as_deref() == Some(name)))
        }
        "pg_type_is_visible" if relation_of_type(cx, int(0)).is_some() => {
            let name = relation_of_type(cx, int(0)).map_or(String::new(), |found| found.0);
            Ok(Value::Bool(cx.visible_name(&name) == crate::catalog::quote_name(split_name(&name).1)))
        }
        "pg_type_is_visible" => Ok(SqlType::from_oid(int(0) as i32, -1).map_or(Value::Null, |_| Value::Bool(true))),
        "pg_function_is_visible" => Ok(function_name(int(0)).map_or(Value::Null, |_| Value::Bool(true))),
        "pg_table_is_visible" => {
            let Some(name) = relation_name(cx, int(0)) else { return Ok(Value::Null) };
            let (schema, short) = split_name(&name);
            let is_visible = schema != "information_schema" && relation_oid(cx, short) == Some(int(0));
            Ok(Value::Bool(is_visible))
        }
        _ if name.contains("advisory") => advisory(cx, name, args),
        _ => Err(DovetailError::unsupported(&format!("function {name}"))),
    }
}

// ---------------------------------------------------------------------------------------------
// Locks that programs define
// ---------------------------------------------------------------------------------------------

struct Holder {
    session: u32,
    shared: bool,
    /// Until the end of the transaction.
    in_transaction: bool,
    count: usize,
}

/// One number or two are different keys.
type AdvisoryKey = (bool, i64);

#[derive(Default)]
pub(crate) struct AdvisoryLocks {
    held: Mutex<HashMap<AdvisoryKey, Vec<Holder>>>,
    released: Condvar,
}

impl AdvisoryLocks {
    fn lock(&self, db: &crate::Database, key: AdvisoryKey, session: u32, shared: bool, in_transaction: bool, wait: bool) -> Result<bool> {
        loop {
            let mut held = self.held.lock().unwrap();
            let holders = held.entry(key).or_default();
            if holders.iter().all(|h| h.session == session || h.shared && shared) {
                match holders.iter_mut().find(|h| (h.session, h.shared, h.in_transaction) == (session, shared, in_transaction)) {
                    Some(own) => own.count += 1,
                    None => holders.push(Holder { session, shared, in_transaction, count: 1 }),
                }
                return Ok(true);
            }
            if !wait {
                return Ok(false);
            }
            dovetail_common::error::check_query_canceled()?;
            // Its holder may be behind somebody who wants to run exclusively. The transaction keeps the
            // pages of the statement where they are.
            drop(held);
            let transaction = db.txn_mgr.begin().txn_id;
            db.ops.pause(|| {
                let held = self.held.lock().unwrap();
                drop(self.released.wait_timeout(held, Duration::from_millis(5)));
            });
            db.txn_mgr.end_read_only(transaction);
        }
    }

    fn unlock(&self, key: AdvisoryKey, session: u32, shared: bool) -> bool {
        let mut held = self.held.lock().unwrap();
        let Some(holders) = held.get_mut(&key) else { return false };
        let Some(at) = holders.iter().position(|h| (h.session, h.shared, h.in_transaction) == (session, shared, false)) else { return false };
        holders[at].count -= 1;
        if holders[at].count == 0 {
            holders.remove(at);
        }
        if holders.is_empty() {
            held.remove(&key);
        }
        self.released.notify_all();
        true
    }

    /// Releases the locks of a transaction or, at its end, all of a session.
    pub fn release(&self, session: u32, only_transaction: bool) {
        let mut held = self.held.lock().unwrap();
        if held.is_empty() {
            return;
        }
        held.retain(|_, holders| {
            holders.retain(|h| h.session != session || only_transaction && !h.in_transaction);
            !holders.is_empty()
        });
        self.released.notify_all();
    }

    /// Releases what the session has locked outside of transactions.
    fn release_all(&self, session: u32) {
        let mut held = self.held.lock().unwrap();
        held.retain(|_, holders| {
            holders.retain(|h| h.session != session || h.in_transaction);
            !holders.is_empty()
        });
        self.released.notify_all();
    }
}

fn advisory(cx: &Context, name: &str, args: &[Value]) -> Result<Value> {
    let key = match args {
        [Value::Int64(n)] => (false, *n),
        [Value::Int64(a), Value::Int64(b)] => (true, a << 32 | (b & 0xffff_ffff)),
        _ => (false, 0),
    };
    let (locks, session) = (&cx.db.advisory, cx.session.id);
    let shared = name.ends_with("_shared");
    Ok(match name.trim_end_matches("_shared") {
        "pg_advisory_unlock_all" => {
            locks.release_all(session);
            text("")
        }
        "pg_advisory_unlock" => Value::Bool(locks.unlock(key, session, shared)),
        lock => {
            let (tries, in_transaction) = (lock.starts_with("pg_try"), lock.contains("xact"));
            cx.session.has_locked.set(true);
            let got = locks.lock(cx.db, key, session, shared, in_transaction, !tries)?;
            if tries { Value::Bool(got) } else { text("") }
        }
    })
}
