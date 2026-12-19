use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::sync::atomic::Ordering as AtomicOrdering;

use dovetail_common::{DataType, DovetailError, Result, Value};
use dovetail_json::DjbRef;
use dovetail_sql::{CopyDirection, CopyStmt, ShowKind};

use crate::exec::expr::{cast_value, RowLayout};
use crate::exec::functions::format_iso_timestamp;
use crate::{Database, QueryResult};

impl Database {
    /// Returns virtual system catalog rows for `information_schema.*`, `pg_catalog.*`, and `sqlite_master`!
    pub(crate) fn query_system_catalog(&self, qualified_name: &str) -> Option<(RowLayout, Vec<Vec<Value>>)> {
        let lower = qualified_name.to_ascii_lowercase();
        match lower.as_str() {
            "information_schema.tables" | "pg_catalog.pg_tables" => {
                let cols = vec![
                    "table_schema",
                    "table_name",
                    "table_type",
                ];
                let mut rows = Vec::new();
                for tname in self.list_tables() {
                    let ttype = self
                        .table_id(&tname)
                        .and_then(|tid| self.get_table(tid).ok())
                        .map(|e| {
                            if e.constraints.temporary {
                                "LOCAL TEMPORARY"
                            } else {
                                "BASE TABLE"
                            }
                        })
                        .unwrap_or("BASE TABLE");
                    rows.push(vec![
                        Value::Text("public".into()),
                        Value::Text(tname),
                        Value::Text(ttype.into()),
                    ]);
                }
                let mut vnames: Vec<String> = self.views.read().unwrap().keys().cloned().collect();
                vnames.sort();
                for vn in vnames {
                    rows.push(vec![
                        Value::Text("public".into()),
                        Value::Text(vn),
                        Value::Text("VIEW".into()),
                    ]);
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "information_schema.columns" => {
                let cols = vec![
                    "table_schema",
                    "table_name",
                    "column_name",
                    "ordinal_position",
                    "data_type",
                    "is_nullable",
                ];
                let mut rows = Vec::new();
                for tname in self.list_tables() {
                    if let Some(schema) = self.table_schema(&tname) {
                        for (idx, col) in schema.columns.iter().enumerate() {
                            rows.push(vec![
                                Value::Text("public".into()),
                                Value::Text(tname.clone()),
                                Value::Text(col.name.clone()),
                                Value::Int64((idx + 1) as i64),
                                Value::Text(col.data_type.to_string()),
                                Value::Text(if col.nullable { "YES" } else { "NO" }.into()),
                            ]);
                        }
                    }
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "information_schema.views" => {
                let cols = vec!["table_schema", "table_name"];
                let mut vnames: Vec<String> = self.views.read().unwrap().keys().cloned().collect();
                vnames.sort();
                let rows = vnames
                    .into_iter()
                    .map(|vn| vec![Value::Text("public".into()), Value::Text(vn)])
                    .collect();
                Some((make_layout(&lower, &cols), rows))
            }
            "information_schema.triggers" => {
                let cols = vec!["trigger_name", "event_object_table", "action_timing", "event_manipulation"];
                let mut trigs: Vec<_> = self.triggers.read().unwrap().values().cloned().collect();
                trigs.sort_by(|a, b| a.name.cmp(&b.name));
                let rows = trigs
                    .into_iter()
                    .map(|t| {
                        vec![
                            Value::Text(t.name),
                            Value::Text(t.table_name),
                            Value::Text(format!("{:?}", t.timing).to_ascii_uppercase()),
                            Value::Text(format!("{:?}", t.event).to_ascii_uppercase()),
                        ]
                    })
                    .collect();
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_namespace" | "pg_namespace" => {
                let cols = vec!["oid", "nspname", "nspowner"];
                let rows = vec![
                    vec![Value::Int64(11), Value::Text("pg_catalog".into()), Value::Int64(10)],
                    vec![Value::Int64(2200), Value::Text("public".into()), Value::Int64(10)],
                    vec![Value::Int64(13000), Value::Text("information_schema".into()), Value::Int64(10)],
                ];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_database" | "pg_database" => {
                let cols = vec!["oid", "datname", "datdba", "encoding", "datallowconn", "datistemplate"];
                let rows = vec![vec![
                    Value::Int64(16384),
                    Value::Text("dovetail".into()),
                    Value::Int64(10),
                    Value::Int64(6),
                    Value::Bool(true),
                    Value::Bool(false),
                ]];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_class" | "pg_class" => {
                let cols = vec!["oid", "relname", "relnamespace", "relkind", "reltuples", "relhasindex"];
                let mut rows = Vec::new();
                for tname in self.list_tables() {
                    if let Some(tid) = self.table_id(&tname) {
                        if let Ok(entry) = self.get_table(tid) {
                            let has_idx = !entry.json_indexes.read().unwrap().is_empty();
                            let rcnt = entry.constraints.stats_row_count.load(AtomicOrdering::Acquire) as f64;
                            rows.push(vec![
                                Value::Int64(20000 + tid as i64),
                                Value::Text(tname),
                                Value::Int64(2200),
                                Value::Text("r".into()),
                                Value::Float64(rcnt),
                                Value::Bool(has_idx),
                            ]);
                        }
                    }
                }
                let mut vnames: Vec<String> = self.views.read().unwrap().keys().cloned().collect();
                vnames.sort();
                for (vi, vn) in vnames.into_iter().enumerate() {
                    rows.push(vec![
                        Value::Int64(50000 + vi as i64),
                        Value::Text(vn),
                        Value::Int64(2200),
                        Value::Text("v".into()),
                        Value::Float64(0.0),
                        Value::Bool(false),
                    ]);
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_attribute" | "pg_attribute" => {
                let cols = vec!["attrelid", "attname", "atttypid", "attnum", "attnotnull", "attisdropped"];
                let mut rows = Vec::new();
                for tname in self.list_tables() {
                    if let Some(tid) = self.table_id(&tname) {
                        if let Some(schema) = self.table_schema(&tname) {
                            for (i, col) in schema.columns.iter().enumerate() {
                                let pg_oid: i64 = match col.data_type {
                                    DataType::Bool => 16,
                                    DataType::Int64 => 20,
                                    DataType::Float64 => 701,
                                    DataType::Timestamp => 1114,
                                    DataType::Text => 25,
                                    DataType::Blob => 17,
                                    DataType::Jsonb => 3802,
                                    DataType::Decimal => 1700,
                                    DataType::Date => 1082,
                                    DataType::Time => 1083,
                                    DataType::Uuid => 2950,
                                    DataType::Array => 1009,
                                };
                                rows.push(vec![
                                    Value::Int64(20000 + tid as i64),
                                    Value::Text(col.name.clone()),
                                    Value::Int64(pg_oid),
                                    Value::Int64((i + 1) as i64),
                                    Value::Bool(!col.nullable),
                                    Value::Bool(false),
                                ]);
                            }
                        }
                    }
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_type" | "pg_type" => {
                let cols = vec!["oid", "typname", "typnamespace", "typtype"];
                let types = [
                    (16i64, "bool"),
                    (17, "bytea"),
                    (20, "int8"),
                    (23, "int4"),
                    (25, "text"),
                    (701, "float8"),
                    (1009, "_text"),
                    (1082, "date"),
                    (1083, "time"),
                    (1114, "timestamp"),
                    (1700, "numeric"),
                    (2950, "uuid"),
                    (3802, "jsonb"),
                ];
                let rows = types
                    .into_iter()
                    .map(|(oid, name)| {
                        vec![
                            Value::Int64(oid),
                            Value::Text(name.into()),
                            Value::Int64(11),
                            Value::Text("b".into()),
                        ]
                    })
                    .collect();
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_settings" | "pg_settings" => {
                let cols = vec!["name", "setting", "category"];
                let rows = vec![
                    vec![Value::Text("server_version".into()), Value::Text(concat!("15.0 (DovetailDB ", env!("CARGO_PKG_VERSION"), ")").into()), Value::Text("Preset Options".into())],
                    vec![Value::Text("server_encoding".into()), Value::Text("UTF8".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("client_encoding".into()), Value::Text("UTF8".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("TimeZone".into()), Value::Text("UTC".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("DateStyle".into()), Value::Text("ISO, MDY".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("standard_conforming_strings".into()), Value::Text("on".into()), Value::Text("Version and Platform Compatibility".into())],
                    vec![Value::Text("transaction_isolation".into()), Value::Text("repeatable read".into()), Value::Text("Client Connection Defaults".into())],
                ];
                Some((make_layout(&lower, &cols), rows))
            }
            "sqlite_master" | "sqlite_schema" => {
                let cols = vec!["type", "name", "tbl_name"];
                let mut rows = Vec::new();
                for tname in self.list_tables() {
                    rows.push(vec![
                        Value::Text("table".into()),
                        Value::Text(tname.clone()),
                        Value::Text(tname.clone()),
                    ]);
                    if let Some(tid) = self.table_id(&tname) {
                        if let Ok(entry) = self.get_table(tid) {
                            let mut inames: Vec<String> = entry
                                .json_indexes
                                .read()
                                .unwrap()
                                .keys()
                                .filter(|k| !k.starts_with("__unique_"))
                                .cloned()
                                .collect();
                            inames.sort();
                            for iname in inames {
                                rows.push(vec![
                                    Value::Text("index".into()),
                                    Value::Text(iname),
                                    Value::Text(tname.clone()),
                                ]);
                            }
                        }
                    }
                }
                let mut vnames: Vec<String> = self.views.read().unwrap().keys().cloned().collect();
                vnames.sort();
                for vn in vnames {
                    rows.push(vec![
                        Value::Text("view".into()),
                        Value::Text(vn.clone()),
                        Value::Text(vn),
                    ]);
                }
                let mut trigs: Vec<_> = self.triggers.read().unwrap().values().cloned().collect();
                trigs.sort_by(|a, b| a.name.cmp(&b.name));
                for t in trigs {
                    rows.push(vec![
                        Value::Text("trigger".into()),
                        Value::Text(t.name),
                        Value::Text(t.table_name),
                    ]);
                }
                Some((make_layout(&lower, &cols), rows))
            }
            _ => None,
        }
    }

    pub(crate) fn exec_show(&self, kind: &ShowKind) -> Result<QueryResult> {
        match kind {
            ShowKind::Tables => {
                let rows = self
                    .list_tables()
                    .into_iter()
                    .map(|t| vec![Value::Text(t)])
                    .collect();
                Ok(QueryResult {
                    columns: vec!["table_name".into()],
                    rows,
                    rows_affected: 0,
                })
            }
            ShowKind::Views => {
                let mut vnames: Vec<String> = self.views.read().unwrap().keys().cloned().collect();
                vnames.sort();
                Ok(QueryResult {
                    columns: vec!["view_name".into()],
                    rows: vnames.into_iter().map(|v| vec![Value::Text(v)]).collect(),
                    rows_affected: 0,
                })
            }
            ShowKind::Triggers => {
                let mut trigs: Vec<_> = self.triggers.read().unwrap().values().cloned().collect();
                trigs.sort_by(|a, b| a.name.cmp(&b.name));
                let rows = trigs
                    .into_iter()
                    .map(|t| {
                        vec![
                            Value::Text(t.name),
                            Value::Text(t.table_name),
                            Value::Text(format!("{:?}", t.timing).to_ascii_uppercase()),
                            Value::Text(format!("{:?}", t.event).to_ascii_uppercase()),
                        ]
                    })
                    .collect();
                Ok(QueryResult {
                    columns: vec!["trigger_name".into(), "table_name".into(), "timing".into(), "event".into()],
                    rows,
                    rows_affected: 0,
                })
            }
            ShowKind::Indexes(filter_tbl) => {
                let mut rows = Vec::new();
                let tnames = match filter_tbl {
                    Some(t) => vec![t.clone()],
                    None => self.list_tables(),
                };
                for tname in tnames {
                    if let Some(tid) = self.table_id(&tname) {
                        if let Ok(entry) = self.get_table(tid) {
                            let idxs = entry.json_indexes.read().unwrap();
                            let mut names: Vec<_> = idxs.keys().cloned().collect();
                            names.sort();
                            for iname in names {
                                if iname.starts_with("__unique_") {
                                    continue;
                                }
                                let idx = &idxs[&iname];
                                let kind_str = match &idx.kind {
                                    crate::JsonIndexKind::ScalarBTree => "BTREE",
                                    crate::JsonIndexKind::CompositeBTree { .. } => "COMPOSITE_BTREE",
                                    crate::JsonIndexKind::PathExpression { .. } => "JSON_EXPR",
                                    crate::JsonIndexKind::Gin => "GIN",
                                    crate::JsonIndexKind::Fts => "FTS",
                                };
                                let pred = idx
                                    .predicate
                                    .as_ref()
                                    .map(|(s, _, _)| Value::Text(s.clone()))
                                    .unwrap_or(Value::Null);
                                rows.push(vec![
                                    Value::Text(tname.clone()),
                                    Value::Text(iname),
                                    Value::Text(kind_str.into()),
                                    pred,
                                ]);
                            }
                        }
                    }
                }
                Ok(QueryResult {
                    columns: vec!["table_name".into(), "index_name".into(), "kind".into(), "predicate".into()],
                    rows,
                    rows_affected: 0,
                })
            }
        }
    }

    pub(crate) fn exec_describe_table(&self, table_name: &str) -> Result<QueryResult> {
        let tid = self.table_id(table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", table_name))
        })?;
        let entry = self.get_table(tid)?;
        let mut rows = Vec::with_capacity(entry.schema.columns.len());
        for (i, col) in entry.schema.columns.iter().enumerate() {
            let is_pk = !entry.constraints.synthetic_pk && i == entry.schema.primary_key_col;
            let def_str = entry
                .constraints
                .defaults
                .get(i)
                .and_then(|d| d.as_ref())
                .map(|v| Value::Text(format!("{:?}", v)))
                .unwrap_or(Value::Null);
            rows.push(vec![
                Value::Int64(i as i64),
                Value::Text(col.name.clone()),
                Value::Text(col.data_type.to_string()),
                Value::Bool(!col.nullable),
                def_str,
                Value::Bool(is_pk),
            ]);
        }
        Ok(QueryResult {
            columns: vec![
                "cid".into(),
                "name".into(),
                "type".into(),
                "notnull".into(),
                "dflt_value".into(),
                "pk".into(),
            ],
            rows,
            rows_affected: 0,
        })
    }

    pub(crate) fn exec_pragma(&self, name: &str, arg: Option<&str>) -> Result<QueryResult> {
        match name {
            "table_info" => {
                let tbl = arg.ok_or_else(|| {
                    DovetailError::InvalidArgument("PRAGMA table_info(table_name) requires a table name".into())
                })?;
                self.exec_describe_table(tbl)
            }
            "table_list" => self.exec_show(&ShowKind::Tables),
            "index_list" => self.exec_show(&ShowKind::Indexes(arg.map(|s| s.to_owned()))),
            "journal_mode" => Ok(QueryResult {
                columns: vec!["journal_mode".into()],
                rows: vec![vec![Value::Text("wal".into())]],
                rows_affected: 0,
            }),
            "page_size" => Ok(QueryResult {
                columns: vec!["page_size".into()],
                rows: vec![vec![Value::Int64(16384)]],
                rows_affected: 0,
            }),
            "version" => Ok(QueryResult {
                columns: vec!["version".into()],
                rows: vec![vec![Value::Text(concat!("DovetailDB ", env!("CARGO_PKG_VERSION")).into())]],
                rows_affected: 0,
            }),
            "integrity_check" => {
                let msgs = self.verify_integrity(false);
                Ok(QueryResult {
                    columns: vec!["integrity_check".into()],
                    rows: msgs.into_iter().map(|m| vec![Value::Text(m)]).collect(),
                    rows_affected: 0,
                })
            }
            "quick_check" => {
                let msgs = self.verify_integrity(true);
                Ok(QueryResult {
                    columns: vec!["quick_check".into()],
                    rows: msgs.into_iter().map(|m| vec![Value::Text(m)]).collect(),
                    rows_affected: 0,
                })
            }
            other => Err(DovetailError::InvalidArgument(format!(
                "Unsupported PRAGMA '{}'",
                other
            ))),
        }
    }

    /// `COPY table [(cols)] FROM 'file.csv' [CSV] [HEADER] [DELIMITER ',']`
    /// and `COPY table [(cols)] TO 'file.csv' [CSV] [HEADER] [DELIMITER ',']`.
    pub(crate) fn exec_copy(&self, cp: &CopyStmt) -> Result<QueryResult> {
        let tid = self.table_id(&cp.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", cp.table_name))
        })?;
        let entry = self.get_table(tid)?;
        let schema = &entry.schema;

        let col_indices: Vec<usize> = match &cp.columns {
            Some(names) => {
                let mut out = Vec::with_capacity(names.len());
                for n in names {
                    let idx = schema.column_index(n).ok_or_else(|| {
                        DovetailError::InvalidSchema(format!("Column '{}' not found", n))
                    })?;
                    out.push(idx);
                }
                out
            }
            None => (0..schema.columns.len()).collect(),
        };

        match cp.direction {
            CopyDirection::To => {
                let snap = self.txn_mgr.read_only_snapshot();
                let layout = RowLayout::from_schema(&cp.table_name, schema);
                let rows =
                    self.scan_table_rows_with_filter(tid, &entry, &layout, None, &[], &snap)?;
                let file = File::create(&cp.path)?;
                let mut w = BufWriter::new(file);
                if cp.header {
                    for (i, &ci) in col_indices.iter().enumerate() {
                        if i > 0 {
                            write!(w, "{}", cp.delimiter)?;
                        }
                        write!(w, "{}", csv_escape(&schema.columns[ci].name, cp.delimiter))?;
                    }
                    writeln!(w)?;
                }
                for row in &rows {
                    for (i, &ci) in col_indices.iter().enumerate() {
                        if i > 0 {
                            write!(w, "{}", cp.delimiter)?;
                        }
                        let cell = value_to_csv_cell(&row[ci], &self.json_dict);
                        write!(w, "{}", csv_escape(&cell, cp.delimiter))?;
                    }
                    writeln!(w)?;
                }
                w.flush()?;
                Ok(QueryResult::empty(rows.len() as u64))
            }
            CopyDirection::From => {
                self.ensure_writable()?;
                let file = File::open(&cp.path)?;
                let reader = BufReader::new(file);
                let snap = self.txn_mgr.read_only_snapshot();
                let mut batch: Vec<(i64, Vec<Value>)> = Vec::new();

                for (line_no, line_res) in reader.lines().enumerate() {
                    let line = line_res?;
                    if line_no == 0 && cp.header {
                        continue;
                    }
                    if line.trim().is_empty() {
                        continue;
                    }
                    let fields = parse_csv_line(&line, cp.delimiter);
                    let mut row_vals: Vec<Value> = entry
                        .constraints
                        .defaults
                        .iter()
                        .map(|d| d.clone().unwrap_or(Value::Null))
                        .collect();
                    for (pos, raw_field) in fields.into_iter().enumerate() {
                        if pos >= col_indices.len() {
                            break;
                        }
                        let ci = col_indices[pos];
                        let dt = schema.columns[ci].data_type;
                        row_vals[ci] = if raw_field.is_empty() && schema.columns[ci].nullable {
                            Value::Null
                        } else if dt == DataType::Text {
                            Value::Text(raw_field)
                        } else {
                            cast_value(Value::Text(raw_field), dt, &self.json_dict)?
                        };
                    }
                    if let Some(ai_col) = entry.constraints.auto_inc_col {
                        if matches!(row_vals[ai_col], Value::Null) {
                            let next_id = entry
                                .constraints
                                .next_auto_inc
                                .fetch_add(1, AtomicOrdering::AcqRel) as i64;
                            row_vals[ai_col] = Value::Int64(next_id);
                        } else if let Value::Int64(explicit_id) = row_vals[ai_col] {
                            if explicit_id >= 0 {
                                entry
                                    .constraints
                                    .next_auto_inc
                                    .fetch_max((explicit_id as u64) + 1, AtomicOrdering::AcqRel);
                            }
                        }
                    }
                    let pk = if entry.constraints.synthetic_pk {
                        entry
                            .constraints
                            .next_auto_inc
                            .fetch_add(1, AtomicOrdering::AcqRel) as i64
                    } else {
                        match row_vals[schema.primary_key_col] {
                            Value::Int64(id) => id,
                            _ => {
                                return Err(DovetailError::InvalidArgument(
                                    "COPY FROM requires integer primary key".into(),
                                ));
                            }
                        }
                    };
                    self.enforce_check_constraints(&entry, &row_vals)?;
                    self.enforce_unique_constraints(&entry, pk, &row_vals)?;
                    self.enforce_foreign_keys_on_write(&entry, &row_vals, &snap)?;
                    batch.push((pk, row_vals));
                }
                let count = batch.len() as u64;
                if !batch.is_empty() {
                    self.insert_batch_i64(tid, &batch)?;
                }
                Ok(QueryResult::empty(count))
            }
        }
    }
}

fn make_layout(alias: &str, cols: &[&str]) -> RowLayout {
    RowLayout {
        columns: cols
            .iter()
            .map(|c| (alias.to_owned(), (*c).to_owned()))
            .collect(),
    }
}

fn value_to_csv_cell(v: &Value, dict: &dovetail_json::JsonKeyDict) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Int64(n) => n.to_string(),
        Value::Float64(f) => f.to_string(),
        Value::Decimal(d) => d.to_string(),
        Value::Timestamp(t) => format_iso_timestamp(*t),
        Value::Date(d) => dovetail_common::format_date_days(*d),
        Value::Time(t) => dovetail_common::format_time_micros(*t),
        Value::Uuid(u) => dovetail_common::format_uuid(u),
        Value::Text(s) => s.clone(),
        Value::Jsonb(b) | Value::Array(b) => DjbRef::new(b)
            .map(|r| r.to_owned_value(dict).to_json_string())
            .unwrap_or_default(),
        Value::Blob(b) => format!("\\x{}", b.iter().map(|x| format!("{:02x}", x)).collect::<String>()),
    }
}

fn csv_escape(s: &str, delim: char) -> String {
    if s.contains(delim) || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

fn parse_csv_line(line: &str, delim: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.is_empty() {
            in_quotes = true;
        } else if c == delim {
            fields.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    fields.push(cur);
    fields
}
