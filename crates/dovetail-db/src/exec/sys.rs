use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::sync::atomic::Ordering as AtomicOrdering;

use dovetail_common::{DataType, DovetailError, Result, Value};
use dovetail_json::DjbRef;
use dovetail_sql::{CopyDirection, CopyStmt, ShowKind};

use crate::exec::expr::{cast_value, RowLayout};
use crate::exec::functions::format_iso_timestamp;
use crate::json_index::JsonIndexKind;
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
                            Value::Text(t.name.clone()),
                            Value::Text(t.table_name.clone()),
                            Value::Text(format!("{:?}", t.timing).to_ascii_uppercase()),
                            Value::Text(format!("{:?}", t.event).to_ascii_uppercase()),
                        ]
                    })
                    .collect();
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_namespace" | "pg_namespace" => {
                let cols = vec!["oid", "nspname", "nspowner", "nspacl"];
                let rows = vec![
                    vec![Value::Int64(11), Value::Text("pg_catalog".into()), Value::Int64(10), Value::Null],
                    vec![Value::Int64(2200), Value::Text("public".into()), Value::Int64(10), Value::Null],
                    vec![Value::Int64(13000), Value::Text("information_schema".into()), Value::Int64(10), Value::Null],
                ];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_database" | "pg_database" => {
                let cols = vec![
                    "oid",
                    "datname",
                    "datdba",
                    "encoding",
                    "datcollate",
                    "datctype",
                    "datistemplate",
                    "datallowconn",
                    "datconnlimit",
                    "dattablespace",
                    "datacl",
                ];
                let rows = vec![vec![
                    Value::Int64(16384),
                    Value::Text("dovetail".into()),
                    Value::Int64(10),
                    Value::Int64(6),
                    Value::Text("C.UTF-8".into()),
                    Value::Text("C.UTF-8".into()),
                    Value::Bool(false),
                    Value::Bool(true),
                    Value::Int64(-1),
                    Value::Int64(1663),
                    Value::Null,
                ]];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_class" | "pg_class" => {
                let cols = vec![
                    "oid",
                    "relname",
                    "relnamespace",
                    "reltype",
                    "reloftype",
                    "relowner",
                    "relam",
                    "relfilenode",
                    "reltablespace",
                    "relpages",
                    "reltuples",
                    "relallvisible",
                    "reltoastrelid",
                    "relhasindex",
                    "relisshared",
                    "relpersistence",
                    "relkind",
                    "relnatts",
                    "relchecks",
                    "relhasrules",
                    "relhastriggers",
                    "relhassubclass",
                    "relrowsecurity",
                    "relforcerowsecurity",
                    "relispopulated",
                    "relreplident",
                    "relispartition",
                    "relpartbound",
                    "reloptions",
                    "relacl",
                ];
                let mut rows = Vec::new();
                let trigs_guard = self.triggers.read().unwrap();
                for tname in self.list_tables() {
                    if let Some(tid) = self.table_id(&tname) {
                        if let Ok(entry) = self.get_table(tid) {
                            let idxs = entry.json_indexes.read().unwrap();
                            let has_pk = !entry.constraints.synthetic_pk;
                            let has_idx = has_pk || !idxs.is_empty();
                            let rcnt = entry.constraints.stats_row_count.load(AtomicOrdering::Acquire) as f64;
                            let natts = entry.schema.columns.len() as i64;
                            let nchecks = entry.constraints.check_exprs.len() as i64;
                            let has_trigs = trigs_guard.values().any(|tr| tr.table_name == tname);
                            let rel_oid = 20000 + tid as i64;
                            let persistence = if entry.constraints.temporary { "t" } else { "p" };
                            rows.push(vec![
                                Value::Int64(rel_oid),
                                Value::Text(tname.clone()),
                                Value::Int64(2200),
                                Value::Int64(0),
                                Value::Int64(0),
                                Value::Int64(10),
                                Value::Int64(2),
                                Value::Int64(rel_oid),
                                Value::Int64(1663),
                                Value::Int64(1),
                                Value::Float64(rcnt),
                                Value::Int64(0),
                                Value::Int64(0),
                                Value::Bool(has_idx),
                                Value::Bool(false),
                                Value::Text(persistence.into()),
                                Value::Text("r".into()),
                                Value::Int64(natts),
                                Value::Int64(nchecks),
                                Value::Bool(false),
                                Value::Bool(has_trigs),
                                Value::Bool(false),
                                Value::Bool(false),
                                Value::Bool(false),
                                Value::Bool(true),
                                Value::Text("d".into()),
                                Value::Bool(false),
                                Value::Null,
                                Value::Null,
                                Value::Null,
                            ]);

                            // Emit primary-key index class entry (`relkind = 'i'`)
                            if has_pk {
                                let pk_idx_oid = 60000 + (tid as i64) * 100;
                                rows.push(vec![
                                    Value::Int64(pk_idx_oid),
                                    Value::Text(format!("{}_pkey", tname)),
                                    Value::Int64(2200),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Int64(10),
                                    Value::Int64(403), // btree
                                    Value::Int64(pk_idx_oid),
                                    Value::Int64(1663),
                                    Value::Int64(1),
                                    Value::Float64(rcnt),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Text(persistence.into()),
                                    Value::Text("i".into()),
                                    Value::Int64(1),
                                    Value::Int64(0),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Text("n".into()),
                                    Value::Bool(false),
                                    Value::Null,
                                    Value::Null,
                                    Value::Null,
                                ]);
                            }

                            // Emit secondary/GIN/FTS index class entries (`relkind = 'i'`)
                            let mut idx_names: Vec<String> = idxs.keys().cloned().collect();
                            idx_names.sort();
                            for (seq, iname) in idx_names.iter().enumerate() {
                                let idx_oid = 60000 + (tid as i64) * 100 + (seq as i64) + 1;
                                let relam = match idxs.get(iname).map(|i| &i.kind) {
                                    Some(JsonIndexKind::Gin | JsonIndexKind::Fts) => 2742, // gin
                                    _ => 403, // btree
                                };
                                rows.push(vec![
                                    Value::Int64(idx_oid),
                                    Value::Text(iname.clone()),
                                    Value::Int64(2200),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Int64(10),
                                    Value::Int64(relam),
                                    Value::Int64(idx_oid),
                                    Value::Int64(1663),
                                    Value::Int64(1),
                                    Value::Float64(rcnt),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Text(persistence.into()),
                                    Value::Text("i".into()),
                                    Value::Int64(1),
                                    Value::Int64(0),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Text("n".into()),
                                    Value::Bool(false),
                                    Value::Null,
                                    Value::Null,
                                    Value::Null,
                                ]);
                            }
                        }
                    }
                }
                drop(trigs_guard);
                let mut vnames: Vec<String> = self.views.read().unwrap().keys().cloned().collect();
                vnames.sort();
                for (vi, vn) in vnames.into_iter().enumerate() {
                    let v_oid = 50000 + vi as i64;
                    rows.push(vec![
                        Value::Int64(v_oid),
                        Value::Text(vn),
                        Value::Int64(2200),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(10),
                        Value::Int64(0),
                        Value::Int64(v_oid),
                        Value::Int64(1663),
                        Value::Int64(0),
                        Value::Float64(0.0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Text("p".into()),
                        Value::Text("v".into()),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(true),
                        Value::Text("n".into()),
                        Value::Bool(false),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                    ]);
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_attribute" | "pg_attribute" => {
                let cols = vec![
                    "attrelid",
                    "attname",
                    "atttypid",
                    "attstattarget",
                    "attlen",
                    "attnum",
                    "attndims",
                    "attcacheoff",
                    "atttypmod",
                    "attbyval",
                    "attalign",
                    "attstorage",
                    "attnotnull",
                    "atthasdef",
                    "atthasmissing",
                    "attidentity",
                    "attgenerated",
                    "attisdropped",
                    "attislocal",
                    "attinhcount",
                    "attcollation",
                    "attacl",
                    "attoptions",
                ];
                let mut rows = Vec::new();
                for tname in self.list_tables() {
                    if let Some(tid) = self.table_id(&tname) {
                        if let Ok(entry) = self.get_table(tid) {
                            let rel_oid = 20000 + tid as i64;
                            for (i, col) in entry.schema.columns.iter().enumerate() {
                                let (pg_oid, attlen, attbyval): (i64, i64, bool) = if let Some(&(_, oid, sz)) =
                                    entry
                                        .constraints
                                        .pg_col_oids
                                        .iter()
                                        .find(|&&(ci, _, _)| ci as usize == i)
                                {
                                    (oid as i64, sz as i64, sz > 0)
                                } else {
                                    match col.data_type {
                                        DataType::Bool => (16, 1, true),
                                        DataType::Int64 => (20, 8, true),
                                        DataType::Float64 => (701, 8, true),
                                        DataType::Timestamp => (1114, 8, true),
                                        DataType::TimestampTz => (1184, 8, true),
                                        DataType::Text => (25, -1, false),
                                        DataType::Blob => (17, -1, false),
                                        DataType::Jsonb => (3802, -1, false),
                                        DataType::Decimal => (1700, -1, false),
                                        DataType::Date => (1082, 4, true),
                                        DataType::Time => (1083, 8, true),
                                        DataType::Uuid => (2950, 16, false),
                                        DataType::Array => (1009, -1, false),
                                    }
                                };
                                let has_def = entry
                                    .constraints
                                    .defaults
                                    .get(i)
                                    .and_then(|d| d.as_ref())
                                    .is_some();
                                let is_identity = entry.constraints.auto_inc_col == Some(i);
                                rows.push(vec![
                                    Value::Int64(rel_oid),
                                    Value::Text(col.name.clone()),
                                    Value::Int64(pg_oid),
                                    Value::Int64(-1),
                                    Value::Int64(attlen),
                                    Value::Int64((i + 1) as i64),
                                    Value::Int64(if col.data_type == DataType::Array { 1 } else { 0 }),
                                    Value::Int64(-1),
                                    Value::Int64(-1),
                                    Value::Bool(attbyval),
                                    Value::Text("d".into()),
                                    Value::Text(if attlen < 0 { "x" } else { "p" }.into()),
                                    Value::Bool(!col.nullable),
                                    Value::Bool(has_def),
                                    Value::Bool(false),
                                    Value::Text(if is_identity { "d" } else { "" }.into()),
                                    Value::Text(String::new()),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Null,
                                    Value::Null,
                                ]);
                            }
                        }
                    }
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_attrdef" | "pg_attrdef" => {
                let cols = vec!["oid", "adrelid", "adnum", "adbin"];
                let mut rows = Vec::new();
                let mut def_oid = 90000i64;
                for tname in self.list_tables() {
                    if let Some(tid) = self.table_id(&tname) {
                        if let Ok(entry) = self.get_table(tid) {
                            let rel_oid = 20000 + tid as i64;
                            for (i, dopt) in entry.constraints.defaults.iter().enumerate() {
                                if let Some(val) = dopt {
                                    def_oid += 1;
                                    rows.push(vec![
                                        Value::Int64(def_oid),
                                        Value::Int64(rel_oid),
                                        Value::Int64((i + 1) as i64),
                                        Value::Text(format!("{:?}", val)),
                                    ]);
                                }
                            }
                        }
                    }
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_constraint" | "pg_constraint" => {
                let cols = vec![
                    "oid",
                    "conname",
                    "connamespace",
                    "contype",
                    "condeferrable",
                    "condeferred",
                    "convalidated",
                    "conrelid",
                    "contypid",
                    "conindid",
                    "conparentid",
                    "confrelid",
                    "confupdtype",
                    "confdeltype",
                    "confmatchtype",
                    "conislocal",
                    "coninhcount",
                    "connoinherit",
                    "conkey",
                    "confkey",
                    "conbin",
                ];
                let mut rows = Vec::new();
                for tname in self.list_tables() {
                    if let Some(tid) = self.table_id(&tname) {
                        if let Ok(entry) = self.get_table(tid) {
                            let rel_oid = 20000 + tid as i64;
                            let mut seq = 0i64;

                            // Primary Key constraint
                            if !entry.constraints.synthetic_pk {
                                seq += 1;
                                let pk_idx_oid = 60000 + (tid as i64) * 100;
                                let pk_att = (entry.schema.primary_key_col + 1) as i64;
                                rows.push(vec![
                                    Value::Int64(70000 + (tid as i64) * 100 + seq),
                                    Value::Text(format!("{}_pkey", tname)),
                                    Value::Int64(2200),
                                    Value::Text("p".into()),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Int64(rel_oid),
                                    Value::Int64(0),
                                    Value::Int64(pk_idx_oid),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Text(" ".into()),
                                    Value::Text(" ".into()),
                                    Value::Text(" ".into()),
                                    Value::Bool(true),
                                    Value::Int64(0),
                                    Value::Bool(true),
                                    Value::Text(format!("{{{}}}", pk_att)),
                                    Value::Null,
                                    Value::Null,
                                ]);
                            }

                            // Single-column UNIQUE constraints
                            for &ucol in &entry.constraints.unique_cols {
                                seq += 1;
                                let cname = entry
                                    .schema
                                    .columns
                                    .get(ucol)
                                    .map(|c| c.name.as_str())
                                    .unwrap_or("col");
                                rows.push(vec![
                                    Value::Int64(70000 + (tid as i64) * 100 + seq),
                                    Value::Text(format!("{}_{}_key", tname, cname)),
                                    Value::Int64(2200),
                                    Value::Text("u".into()),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Int64(rel_oid),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Text(" ".into()),
                                    Value::Text(" ".into()),
                                    Value::Text(" ".into()),
                                    Value::Bool(true),
                                    Value::Int64(0),
                                    Value::Bool(true),
                                    Value::Text(format!("{{{}}}", ucol + 1)),
                                    Value::Null,
                                    Value::Null,
                                ]);
                            }

                            // Foreign Keys
                            for fk in &entry.constraints.foreign_keys {
                                seq += 1;
                                let ref_oid = self
                                    .table_id(&fk.ref_table)
                                    .map(|rtid| 20000 + rtid as i64)
                                    .unwrap_or(0);
                                let ref_att = self
                                    .table_schema(&fk.ref_table)
                                    .and_then(|s| s.column_index(&fk.ref_col))
                                    .map(|i| i + 1)
                                    .unwrap_or(1);
                                let cname = entry
                                    .schema
                                    .columns
                                    .get(fk.col_idx)
                                    .map(|c| c.name.as_str())
                                    .unwrap_or("col");
                                rows.push(vec![
                                    Value::Int64(70000 + (tid as i64) * 100 + seq),
                                    Value::Text(format!("{}_{}_fkey", tname, cname)),
                                    Value::Int64(2200),
                                    Value::Text("f".into()),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Int64(rel_oid),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Int64(ref_oid),
                                    Value::Text("a".into()),
                                    Value::Text("a".into()),
                                    Value::Text("s".into()),
                                    Value::Bool(true),
                                    Value::Int64(0),
                                    Value::Bool(true),
                                    Value::Text(format!("{{{}}}", fk.col_idx + 1)),
                                    Value::Text(format!("{{{}}}", ref_att)),
                                    Value::Null,
                                ]);
                            }

                            // CHECK constraints
                            for (ci, chk) in entry.constraints.check_exprs.iter().enumerate() {
                                seq += 1;
                                rows.push(vec![
                                    Value::Int64(70000 + (tid as i64) * 100 + seq),
                                    Value::Text(format!("{}_check_{}", tname, ci + 1)),
                                    Value::Int64(2200),
                                    Value::Text("c".into()),
                                    Value::Bool(false),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Int64(rel_oid),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Int64(0),
                                    Value::Text(" ".into()),
                                    Value::Text(" ".into()),
                                    Value::Text(" ".into()),
                                    Value::Bool(true),
                                    Value::Int64(0),
                                    Value::Bool(true),
                                    Value::Null,
                                    Value::Null,
                                    Value::Text(chk.clone()),
                                ]);
                            }
                        }
                    }
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_index" | "pg_index" => {
                let cols = vec![
                    "indexrelid",
                    "indrelid",
                    "indnatts",
                    "indnkeyatts",
                    "indisunique",
                    "indisprimary",
                    "indisexclusion",
                    "indimmediate",
                    "indisclustered",
                    "indisvalid",
                    "indcheckxmin",
                    "indisready",
                    "indislive",
                    "indisreplident",
                    "indkey",
                    "indcollation",
                    "indclass",
                    "indoption",
                    "indexprs",
                    "indpred",
                ];
                let mut rows = Vec::new();
                for tname in self.list_tables() {
                    if let Some(tid) = self.table_id(&tname) {
                        if let Ok(entry) = self.get_table(tid) {
                            let rel_oid = 20000 + tid as i64;
                            if !entry.constraints.synthetic_pk {
                                let pk_idx_oid = 60000 + (tid as i64) * 100;
                                let pk_att = (entry.schema.primary_key_col + 1).to_string();
                                rows.push(vec![
                                    Value::Int64(pk_idx_oid),
                                    Value::Int64(rel_oid),
                                    Value::Int64(1),
                                    Value::Int64(1),
                                    Value::Bool(true),
                                    Value::Bool(true),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Bool(false),
                                    Value::Bool(true),
                                    Value::Bool(true),
                                    Value::Bool(false),
                                    Value::Text(pk_att),
                                    Value::Text("0".into()),
                                    Value::Text("0".into()),
                                    Value::Text("0".into()),
                                    Value::Null,
                                    Value::Null,
                                ]);
                            }
                            let idxs = entry.json_indexes.read().unwrap();
                            let mut idx_names: Vec<String> = idxs.keys().cloned().collect();
                            idx_names.sort();
                            for (seq, iname) in idx_names.iter().enumerate() {
                                if let Some(idx) = idxs.get(iname) {
                                    let idx_oid = 60000 + (tid as i64) * 100 + (seq as i64) + 1;
                                    let (natts, indkey) = match &idx.kind {
                                        JsonIndexKind::CompositeBTree { col_indices } => {
                                            let ks: Vec<String> = col_indices
                                                .iter()
                                                .map(|c| (c + 1).to_string())
                                                .collect();
                                            (col_indices.len() as i64, ks.join(" "))
                                        }
                                        _ => (1, (idx.json_col_idx + 1).to_string()),
                                    };
                                    let pred = idx
                                        .predicate
                                        .as_ref()
                                        .map(|(s, _, _)| Value::Text(s.clone()))
                                        .unwrap_or(Value::Null);
                                    rows.push(vec![
                                        Value::Int64(idx_oid),
                                        Value::Int64(rel_oid),
                                        Value::Int64(natts),
                                        Value::Int64(natts),
                                        Value::Bool(idx.unique),
                                        Value::Bool(false),
                                        Value::Bool(false),
                                        Value::Bool(true),
                                        Value::Bool(false),
                                        Value::Bool(true),
                                        Value::Bool(false),
                                        Value::Bool(true),
                                        Value::Bool(true),
                                        Value::Bool(false),
                                        Value::Text(indkey),
                                        Value::Text("0".into()),
                                        Value::Text("0".into()),
                                        Value::Text("0".into()),
                                        Value::Null,
                                        pred,
                                    ]);
                                }
                            }
                        }
                    }
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_type" | "pg_type" => {
                let cols = vec![
                    "oid",
                    "typname",
                    "typnamespace",
                    "typowner",
                    "typlen",
                    "typbyval",
                    "typtype",
                    "typcategory",
                    "typispreferred",
                    "typisdefined",
                    "typdelim",
                    "typrelid",
                    "typelem",
                    "typarray",
                    "typinput",
                    "typoutput",
                    "typreceive",
                    "typsend",
                    "typbasetype",
                    "typtypmod",
                    "typndims",
                    "typnotnull",
                    "typdefault",
                ];
                // (oid, name, typlen, typbyval, typcategory, typelem, typarray, typreceive)
                // typreceive = 2400 matches pg_proc 'array_recv' so drivers like Npgsql classify arrays as 'a'.
                let types: [(i64, &str, i64, bool, &str, i64, i64, i64); 36] = [
                    (16, "bool", 1, true, "B", 0, 1000, 0),
                    (17, "bytea", -1, false, "U", 0, 1001, 0),
                    (18, "char", 1, true, "S", 0, 1002, 0),
                    (19, "name", 64, false, "S", 18, 1003, 0),
                    (20, "int8", 8, true, "N", 0, 1016, 0),
                    (21, "int2", 2, true, "N", 0, 1005, 0),
                    (23, "int4", 4, true, "N", 0, 1007, 0),
                    (25, "text", -1, false, "S", 0, 1009, 0),
                    (26, "oid", 4, true, "N", 0, 1028, 0),
                    (114, "json", -1, false, "U", 0, 199, 0),
                    (700, "float4", 4, true, "N", 0, 1021, 0),
                    (701, "float8", 8, true, "N", 0, 1022, 0),
                    (1042, "bpchar", -1, false, "S", 0, 1014, 0),
                    (1043, "varchar", -1, false, "S", 0, 1015, 0),
                    (1082, "date", 4, true, "D", 0, 1182, 0),
                    (1083, "time", 8, true, "D", 0, 1183, 0),
                    (1114, "timestamp", 8, true, "D", 0, 1115, 0),
                    (1184, "timestamptz", 8, true, "D", 0, 1185, 0),
                    (1700, "numeric", -1, false, "N", 0, 1231, 0),
                    (2205, "regclass", 4, true, "N", 0, 2210, 0),
                    (2950, "uuid", 16, false, "U", 0, 2951, 0),
                    (3802, "jsonb", -1, false, "U", 0, 3807, 0),
                    // Standard PostgreSQL array types (typreceive = 2400 -> array_recv)
                    (1000, "_bool", -1, false, "A", 16, 0, 2400),
                    (1001, "_bytea", -1, false, "A", 17, 0, 2400),
                    (1005, "_int2", -1, false, "A", 21, 0, 2400),
                    (1007, "_int4", -1, false, "A", 23, 0, 2400),
                    (1009, "_text", -1, false, "A", 25, 0, 2400),
                    (1015, "_varchar", -1, false, "A", 1043, 0, 2400),
                    (1016, "_int8", -1, false, "A", 20, 0, 2400),
                    (1021, "_float4", -1, false, "A", 700, 0, 2400),
                    (1022, "_float8", -1, false, "A", 701, 0, 2400),
                    (1115, "_timestamp", -1, false, "A", 1114, 0, 2400),
                    (1182, "_date", -1, false, "A", 1082, 0, 2400),
                    (1185, "_timestamptz", -1, false, "A", 1184, 0, 2400),
                    (1231, "_numeric", -1, false, "A", 1700, 0, 2400),
                    (2951, "_uuid", -1, false, "A", 2950, 0, 2400),
                ];
                let rows: Vec<Vec<Value>> = types
                    .into_iter()
                    .map(|(oid, name, len, byval, cat, elem, arr, recv)| {
                        vec![
                            Value::Int64(oid),
                            Value::Text(name.into()),
                            Value::Int64(11),
                            Value::Int64(10),
                            Value::Int64(len),
                            Value::Bool(byval),
                            Value::Text("b".into()),
                            Value::Text(cat.into()),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Text(",".into()),
                            Value::Int64(0),
                            Value::Int64(elem),
                            Value::Int64(arr),
                            Value::Text(format!("{}_in", name)),
                            Value::Text(format!("{}_out", name)),
                            Value::Int64(recv),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(-1),
                            Value::Int64(0),
                            Value::Bool(false),
                            Value::Null,
                        ]
                    })
                    .collect();
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_settings" | "pg_settings" => {
                let cols = vec!["name", "setting", "category"];
                let rows = vec![
                    vec![Value::Text("server_version".into()), Value::Text(concat!("15.0 (DovetailDB ", env!("CARGO_PKG_VERSION"), ")").into()), Value::Text("Preset Options".into())],
                    vec![Value::Text("server_version_num".into()), Value::Text("150000".into()), Value::Text("Preset Options".into())],
                    vec![Value::Text("max_index_keys".into()), Value::Text("32".into()), Value::Text("Preset Options".into())],
                    vec![Value::Text("max_identifier_length".into()), Value::Text("63".into()), Value::Text("Preset Options".into())],
                    vec![Value::Text("integer_datetimes".into()), Value::Text("on".into()), Value::Text("Preset Options".into())],
                    vec![Value::Text("server_encoding".into()), Value::Text("UTF8".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("client_encoding".into()), Value::Text("UTF8".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("TimeZone".into()), Value::Text("UTC".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("DateStyle".into()), Value::Text("ISO, MDY".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("bytea_output".into()), Value::Text("hex".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("standard_conforming_strings".into()), Value::Text("on".into()), Value::Text("Version and Platform Compatibility".into())],
                    vec![Value::Text("transaction_isolation".into()), Value::Text("repeatable read".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("default_transaction_isolation".into()), Value::Text("repeatable read".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("transaction_read_only".into()), Value::Text("off".into()), Value::Text("Client Connection Defaults".into())],
                    vec![Value::Text("default_transaction_read_only".into()), Value::Text("off".into()), Value::Text("Client Connection Defaults".into())],
                ];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_roles" | "pg_roles" | "pg_catalog.pg_authid" | "pg_authid" | "pg_catalog.pg_user" | "pg_user" => {
                let cols = vec![
                    "oid",
                    "rolname",
                    "rolsuper",
                    "rolinherit",
                    "rolcreaterole",
                    "rolcreatedb",
                    "rolcanlogin",
                    "rolreplication",
                    "rolbypassrls",
                    "rolconnlimit",
                    "rolvaliduntil",
                ];
                let rows = vec![vec![
                    Value::Int64(10),
                    Value::Text("postgres".into()),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(false),
                    Value::Bool(true),
                    Value::Int64(-1),
                    Value::Null,
                ]];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_tablespace" | "pg_tablespace" => {
                let cols = vec!["oid", "spcname", "spcowner", "spcacl", "spcoptions"];
                let rows = vec![
                    vec![Value::Int64(1663), Value::Text("pg_default".into()), Value::Int64(10), Value::Null, Value::Null],
                    vec![Value::Int64(1664), Value::Text("pg_global".into()), Value::Int64(10), Value::Null, Value::Null],
                ];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_conversion" | "pg_conversion" => {
                let cols = vec!["oid", "conname", "connamespace", "conowner", "conforencoding", "contoencoding", "condefault"];
                let rows = vec![vec![
                    Value::Int64(1),
                    Value::Text("utf8_to_utf8".into()),
                    Value::Int64(11),
                    Value::Int64(10),
                    Value::Int64(6),
                    Value::Int64(6),
                    Value::Bool(true),
                ]];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_am" | "pg_am" => {
                let cols = vec!["oid", "amname", "amhandler", "amtype"];
                let rows = vec![
                    vec![Value::Int64(2), Value::Text("heap".into()), Value::Text("heap_tableam_handler".into()), Value::Text("t".into())],
                    vec![Value::Int64(403), Value::Text("btree".into()), Value::Text("bthandler".into()), Value::Text("i".into())],
                    vec![Value::Int64(405), Value::Text("hash".into()), Value::Text("hashhandler".into()), Value::Text("i".into())],
                    vec![Value::Int64(2742), Value::Text("gin".into()), Value::Text("ginhandler".into()), Value::Text("i".into())],
                ];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_language" | "pg_language" => {
                let cols = vec!["oid", "lanname", "lanowner", "lanispl", "lanpltrusted", "lanacl"];
                let rows = vec![
                    vec![Value::Int64(12), Value::Text("internal".into()), Value::Int64(10), Value::Bool(false), Value::Bool(false), Value::Null],
                    vec![Value::Int64(14), Value::Text("sql".into()), Value::Int64(10), Value::Bool(false), Value::Bool(true), Value::Null],
                ];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_collation" | "pg_collation" => {
                let cols = vec!["oid", "collname", "collnamespace", "collowner", "collprovider", "collencoding", "collcollate", "collctype"];
                let rows = vec![
                    vec![Value::Int64(100), Value::Text("default".into()), Value::Int64(11), Value::Int64(10), Value::Text("d".into()), Value::Int64(-1), Value::Text("C.UTF-8".into()), Value::Text("C.UTF-8".into())],
                    vec![Value::Int64(950), Value::Text("C".into()), Value::Int64(11), Value::Int64(10), Value::Text("c".into()), Value::Int64(-1), Value::Text("C".into()), Value::Text("C".into())],
                ];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_description" | "pg_description" => {
                let cols = vec!["objoid", "classoid", "objsubid", "description"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_shdescription" | "pg_shdescription" => {
                let cols = vec!["objoid", "classoid", "description"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_trigger" | "pg_trigger" => {
                let cols = vec!["oid", "tgrelid", "tgparentid", "tgname", "tgfoid", "tgtype", "tgenabled", "tgisinternal", "tgconstrrelid", "tgconstrindid", "tgconstraint", "tgdeferrable", "tginitdeferred", "tgnargs", "tgattr", "tgargs", "tgqual"];
                let mut trigs: Vec<_> = self.triggers.read().unwrap().values().cloned().collect();
                trigs.sort_by(|a, b| a.name.cmp(&b.name));
                let rows = trigs
                    .into_iter()
                    .enumerate()
                    .map(|(idx, t)| {
                        let rel_oid = self.table_id(&t.table_name).map(|id| 20000 + id as i64).unwrap_or(0);
                        vec![
                            Value::Int64(80000 + idx as i64),
                            Value::Int64(rel_oid),
                            Value::Int64(0),
                            Value::Text(t.name.clone()),
                            Value::Int64(0),
                            Value::Int64(1),
                            Value::Text("O".into()),
                            Value::Bool(false),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Int64(0),
                            Value::Text(String::new()),
                            Value::Null,
                            Value::Null,
                        ]
                    })
                    .collect();
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_views" | "pg_views" => {
                let cols = vec!["schemaname", "viewname", "viewowner", "definition"];
                let views_guard = self.views.read().unwrap();
                let mut vnames: Vec<String> = views_guard.keys().cloned().collect();
                vnames.sort();
                let rows = vnames
                    .into_iter()
                    .map(|vn| {
                        let def = views_guard
                            .get(&vn)
                            .map(|s| format!("{:?}", s))
                            .unwrap_or_default();
                        vec![
                            Value::Text("public".into()),
                            Value::Text(vn),
                            Value::Text("postgres".into()),
                            Value::Text(def),
                        ]
                    })
                    .collect();
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_inherits" | "pg_inherits" => {
                let cols = vec!["inhrelid", "inhparent", "inhseqno", "inhdetachpending"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_default_acl" | "pg_default_acl" => {
                let cols = vec!["oid", "defaclrole", "defaclnamespace", "defaclobjtype", "defaclacl"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_proc" | "pg_proc" => {
                let cols = vec![
                    "oid", "proname", "pronamespace", "proowner", "prolang", "procost",
                    "prorows", "provariadic", "prokind", "prosecdef", "proleakproof",
                    "proisstrict", "proretset", "provolatile", "proparallel", "pronargs",
                    "pronargdefaults", "prorettype", "proargtypes", "proallargtypes",
                    "proargmodes", "proargnames", "proargdefaults", "prosrc", "probin", "proacl",
                ];
                let rows = vec![vec![
                    Value::Int64(2400),
                    Value::Text("array_recv".into()),
                    Value::Int64(11),
                    Value::Int64(10),
                    Value::Int64(12),
                    Value::Float64(1.0),
                    Value::Float64(0.0),
                    Value::Int64(0),
                    Value::Text("f".into()),
                    Value::Bool(false),
                    Value::Bool(false),
                    Value::Bool(true),
                    Value::Bool(false),
                    Value::Text("s".into()),
                    Value::Text("s".into()),
                    Value::Int64(3),
                    Value::Int64(0),
                    Value::Int64(2277),
                    Value::Text("2281 26 23".into()),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Text("array_recv".into()),
                    Value::Null,
                    Value::Null,
                ]];
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_extension" | "pg_extension" => {
                let cols = vec!["oid", "extname", "extowner", "extnamespace", "extrelocatable", "extversion", "extconfig", "extcondition"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_enum" | "pg_enum" => {
                let cols = vec!["oid", "enumtypid", "enumsortorder", "enumlabel"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_sequences" | "pg_sequences" => {
                let cols = vec!["schemaname", "sequencename", "sequenceowner", "data_type", "start_value", "min_value", "max_value", "increment_by", "cycle", "cache_size", "last_value"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_matviews" | "pg_matviews" => {
                let cols = vec!["schemaname", "matviewname", "matviewowner", "tablespace", "hasindexes", "ispopulated", "definition"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_rules" | "pg_rules" | "pg_catalog.pg_rewrite" | "pg_rewrite" => {
                let cols = vec!["oid", "rulename", "ev_class", "schemaname", "tablename", "definition"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_depend" | "pg_depend" => {
                let cols = vec!["classid", "objid", "objsubid", "refclassid", "refobjid", "refobjsubid", "deptype"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_opclass" | "pg_opclass" => {
                let cols = vec!["oid", "opcmethod", "opcname", "opcnamespace", "opcowner", "opcfamily", "opcintype", "opcdefault", "opckeytype"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_operator" | "pg_operator" => {
                let cols = vec!["oid", "oprname", "oprnamespace", "oprowner", "oprkind", "oprleft", "oprright", "oprresult"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_cast" | "pg_cast" => {
                let cols = vec!["oid", "castsource", "casttarget", "castfunc", "castcontext", "castmethod"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_aggregate" | "pg_aggregate" => {
                let cols = vec!["aggfnoid", "aggkind", "aggnumdirectargs", "aggtransfn", "aggfinalfn"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_foreign_server" | "pg_foreign_server" => {
                let cols = vec!["oid", "srvname", "srvowner", "srvfdw", "srvtype", "srvversion", "srvacl", "srvoptions"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_foreign_data_wrapper" | "pg_foreign_data_wrapper" => {
                let cols = vec!["oid", "fdwname", "fdwowner", "fdwhandler", "fdwvalidator", "fdwacl", "fdwoptions"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_policy" | "pg_policy" => {
                let cols = vec!["oid", "polname", "polrelid", "polcmd", "polpermissive", "polroles", "polqual", "polwithcheck"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_publication" | "pg_publication" => {
                let cols = vec!["oid", "pubname", "pubowner", "puballtables", "pubinsert", "pubupdate", "pubdelete", "pubtruncate"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_subscription" | "pg_subscription" => {
                let cols = vec!["oid", "subdbid", "subname", "subowner", "subenabled", "subconninfo", "subslotname"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_event_trigger" | "pg_event_trigger" => {
                let cols = vec!["oid", "evtname", "evtevent", "evtowner", "evtfoid", "evtenabled", "evttags"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_range" | "pg_range" => {
                let cols = vec!["rngtypid", "rngsubtype", "rngmultitypid", "rngcollation", "rngsubopc"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_ts_config" | "pg_ts_config" => {
                let cols = vec!["oid", "cfgname", "cfgnamespace", "cfgowner", "cfgparser"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_ts_dict" | "pg_ts_dict" => {
                let cols = vec!["oid", "dictname", "dictnamespace", "dictowner", "dicttemplate", "dictinitoption"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_ts_parser" | "pg_ts_parser" => {
                let cols = vec!["oid", "prsname", "prsnamespace", "prsstart", "prstoken", "prsend", "prsheadline", "prslextype"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_ts_template" | "pg_ts_template" => {
                let cols = vec!["oid", "tmplname", "tmplnamespace", "tmplinit", "tmpllexize"];
                Some((make_layout(&lower, &cols), Vec::new()))
            }
            "pg_catalog.pg_stat_user_tables" | "pg_stat_user_tables" | "pg_catalog.pg_stat_all_tables" | "pg_stat_all_tables" => {
                let cols = vec!["relid", "schemaname", "relname", "seq_scan", "seq_tup_read", "idx_scan", "idx_tup_fetch", "n_live_tup", "n_dead_tup"];
                let mut rows = Vec::new();
                for tname in self.list_tables() {
                    if let Some(tid) = self.table_id(&tname) {
                        if let Ok(entry) = self.get_table(tid) {
                            let rcnt = entry.constraints.stats_row_count.load(AtomicOrdering::Acquire) as i64;
                            rows.push(vec![
                                Value::Int64(20000 + tid as i64),
                                Value::Text("public".into()),
                                Value::Text(tname),
                                Value::Int64(0),
                                Value::Int64(0),
                                Value::Int64(0),
                                Value::Int64(0),
                                Value::Int64(rcnt),
                                Value::Int64(0),
                            ]);
                        }
                    }
                }
                Some((make_layout(&lower, &cols), rows))
            }
            "pg_catalog.pg_stat_activity" | "pg_stat_activity" => {
                let cols = vec!["datid", "datname", "pid", "usename", "application_name", "state", "query"];
                let rows = vec![vec![
                    Value::Int64(16384),
                    Value::Text("dovetail".into()),
                    Value::Int64(std::process::id() as i64),
                    Value::Text("postgres".into()),
                    Value::Text("DovetailDB".into()),
                    Value::Text("active".into()),
                    Value::Text(String::new()),
                ]];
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
                        Value::Text(t.name.clone()),
                        Value::Text(t.table_name.clone()),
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
                            Value::Text(t.name.clone()),
                            Value::Text(t.table_name.clone()),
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
            "work_mem" => {
                if let Some(a) = arg {
                    let bytes: usize = a.trim().parse().map_err(|_| {
                        DovetailError::InvalidArgument(format!("Invalid work_mem value '{}'", a))
                    })?;
                    self.work_mem_bytes.store(bytes, std::sync::atomic::Ordering::Release);
                }
                let cur = self.work_mem_bytes.load(std::sync::atomic::Ordering::Acquire) as i64;
                Ok(QueryResult {
                    columns: vec!["work_mem".into()],
                    rows: vec![vec![Value::Int64(cur)]],
                    rows_affected: 0,
                })
            }
            "dovetail_stats" => {
                let bp = self.pool.stats();
                let bp_used = self.pool.used_frames();
                let ws = self.wal.stats();
                let active_snaps = self.txn_mgr.active_txn_count();
                let vs_len = self.version_store.len();
                let vs_bytes = self.version_store.approx_bytes();
                let ckpt_active = if self.checkpoint_in_progress.load(std::sync::atomic::Ordering::Acquire) { 1 } else { 0 };
                let ckpt_done = self.checkpoints_completed.load(std::sync::atomic::Ordering::Acquire);
                let ckpt_us = self.last_checkpoint_us.load(std::sync::atomic::Ordering::Acquire);
                let work_mem = self.work_mem_bytes.load(std::sync::atomic::Ordering::Acquire);
                Ok(QueryResult {
                    columns: vec!["metric".into(), "value".into()],
                    rows: vec![
                        vec![Value::Text("buffer_pool_used_pages".into()), Value::Int64(bp_used as i64)],
                        vec![Value::Text("buffer_pool_capacity_pages".into()), Value::Int64(bp.capacity_frames as i64)],
                        vec![Value::Text("buffer_pool_hits".into()), Value::Int64(bp.hits as i64)],
                        vec![Value::Text("buffer_pool_misses".into()), Value::Int64(bp.misses as i64)],
                        vec![Value::Text("wal_bytes".into()), Value::Int64(ws.wal_bytes_written as i64)],
                        vec![Value::Text("wal_total_bytes".into()), Value::Int64(ws.total_wal_bytes_written as i64)],
                        vec![Value::Text("active_snapshots".into()), Value::Int64(active_snaps as i64)],
                        vec![Value::Text("version_store_entries".into()), Value::Int64(vs_len as i64)],
                        vec![Value::Text("version_store_bytes".into()), Value::Int64(vs_bytes as i64)],
                        vec![Value::Text("checkpoint_in_progress".into()), Value::Int64(ckpt_active)],
                        vec![Value::Text("checkpoints_completed".into()), Value::Int64(ckpt_done as i64)],
                        vec![Value::Text("last_checkpoint_us".into()), Value::Int64(ckpt_us as i64)],
                        vec![Value::Text("work_mem_bytes".into()), Value::Int64(work_mem as i64)],
                        vec![Value::Text("txn_statuses_len".into()), Value::Int64(self.txn_mgr.status_table_len() as i64)],
                    ],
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
                    self.insert_batch_i64_strict(tid, &batch)?;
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
        Value::TimestampTz(t) => dovetail_common::format_timestamptz_iso(*t),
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
