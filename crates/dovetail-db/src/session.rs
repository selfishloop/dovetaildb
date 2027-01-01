//! What a connection keeps between statements, and the database as one statement sees it.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use dovetail_common::timezone::Zone;
use dovetail_common::unicode::{Charset, Encoding};
use dovetail_common::{DovetailError, Result, SqlType, TableId, TxnId, Value};
use dovetail_json::JsonKeyDict;
use dovetail_query::analyze::write::TargetTable;
use dovetail_query::by_index::{IndexGroup, IndexStep, NullRows};
use dovetail_query::cast::Names;
use dovetail_query::fulltext::Config;
use dovetail_query::eval::{Database as QueryDatabase, Emit, ScanRequest};
use dovetail_query::profile::Profile;
use dovetail_query::plan::{Access, LockedTable, Relation, Row, Table};
use dovetail_query::totals::{Totals, TotalsRequest};
use dovetail_sql::LockWait;
use dovetail_storage::encode_i64_key;
use dovetail_txn::lock_manager::{note_blocker, take_blocker};
use dovetail_txn::Snapshot;

use crate::notify::Requests;
use crate::catalog::{quote_name, Catalog, Change, Position, Sequence, TableEntry};
use crate::read::Part;
use crate::rules::{plan_table, storage_of, Rules};
use crate::tx::{Held, Tx};
use crate::write::{CompiledTriggers, KeptLookups};
use crate::{system, Database};

/// Settings that every session starts with.
const SETTINGS: &[(&str, &str)] = &[
    ("application_name", ""),
    ("bytea_output", "hex"),
    ("client_encoding", "UTF8"),
    ("client_min_messages", "notice"),
    ("datestyle", "ISO, MDY"),
    ("default_transaction_isolation", "read committed"),
    ("default_transaction_read_only", "off"),
    ("extra_float_digits", "1"),
    ("idle_in_transaction_session_timeout", "0"),
    ("integer_datetimes", "on"),
    ("intervalstyle", "postgres"),
    ("default_text_search_config", "pg_catalog.english"),
    ("is_superuser", "on"),
    ("lock_timeout", "0"),
    ("max_identifier_length", "63"),
    ("max_index_keys", "32"),
    ("search_path", "\"$user\", public"),
    ("server_encoding", "UTF8"),
    ("server_version", "18.0"),
    ("server_version_num", "180000"),
    ("standard_conforming_strings", "on"),
    ("statement_timeout", "0"),
    ("timezone", "UTC"),
    ("transaction_isolation", "read committed"),
    ("transaction_read_only", "off"),
    ("work_mem", "16MB"),
];

fn unknown_setting(name: &str) -> DovetailError {
    DovetailError::sql("42704", format!("unrecognized configuration parameter \"{name}\""))
}

/// Refuses a value that would change results in a way that is not supported, instead of ignoring it.
fn checked_setting(name: &str, value: &str) -> Result<String> {
    let invalid = || DovetailError::sql("22023", format!("invalid value for parameter \"{name}\": \"{value}\""));
    let is_one_of = |allowed: &[&str]| allowed.iter().any(|a| a.eq_ignore_ascii_case(value));
    let refused = || Err(DovetailError::unsupported(&format!("the value \"{value}\" for \"{name}\"")));
    match name {
        "default_text_search_config" => Ok(format!("pg_catalog.{}", Config::named(&value.to_ascii_lowercase()).map_err(|e| if e.sqlstate() == "42704" { invalid() } else { e })?.name())),
        "timezone" if is_one_of(&["default", "local"]) => Ok("UTC".into()),
        "timezone" => Ok(Zone::setting(value)?.name().to_owned()),
        "client_encoding" => match Encoding::named(value).ok_or_else(invalid)? {
            // With SQL_ASCII the client wants the bytes as they are.
            Encoding::Other(other) if other != "SQL_ASCII" => refused(),
            encoding => Ok(encoding.name().into()),
        },
        "datestyle" if value.to_ascii_lowercase().contains("iso") || is_one_of(&["mdy"]) => {
            if value.to_ascii_lowercase().contains("dmy") || value.to_ascii_lowercase().contains("ymd") { refused() } else { Ok("ISO, MDY".into()) }
        }
        "datestyle" => refused(),
        "intervalstyle" if is_one_of(&["postgres"]) => Ok("postgres".into()),
        "intervalstyle" | "bytea_output" if name == "intervalstyle" || !is_one_of(&["hex"]) => refused(),
        "standard_conforming_strings" if !is_one_of(&["on", "true", "1", "yes"]) => refused(),
        "server_version" | "server_version_num" | "server_encoding" | "integer_datetimes" | "is_superuser" | "max_identifier_length" | "max_index_keys" => {
            Err(DovetailError::sql("55P02", format!("parameter \"{name}\" cannot be changed")))
        }
        "statement_timeout" | "lock_timeout" | "idle_in_transaction_session_timeout" => {
            let millis = parse_duration(value).ok_or_else(invalid)?;
            Ok(if millis == 0 { "0".into() } else if millis % 1000 == 0 { format!("{}s", millis / 1000) } else { format!("{millis}ms") })
        }
        "work_mem" => {
            let kilobytes = parse_size(value).ok_or_else(invalid)?;
            if !(64..=i32::MAX as usize).contains(&kilobytes) {
                let message = format!("{kilobytes} kB is outside the valid range for parameter \"work_mem\" (64 kB .. 2147483647 kB)");
                return Err(DovetailError::sql("22023", message));
            }
            let units = [("GB", 1 << 20), ("MB", 1 << 10), ("kB", 1)];
            let (unit, size) = units.into_iter().find(|(_, size)| kilobytes % size == 0).unwrap_or(("kB", 1));
            Ok(format!("{}{unit}", kilobytes / size))
        }
        "default_transaction_isolation" | "transaction_isolation" => match &value.to_ascii_lowercase()[..] {
            level @ ("read uncommitted" | "read committed" | "repeatable read" | "serializable") => Ok(level.to_owned()),
            _ => Err(invalid()),
        },
        "default_transaction_read_only" | "transaction_read_only" => match dovetail_query::cast::parse_bool(value) {
            Some(b) => Ok(if b { "on" } else { "off" }.into()),
            None => Err(DovetailError::sql("22023", format!("parameter \"{name}\" requires a Boolean value"))),
        },
        _ => Ok(value.to_owned()),
    }
}

/// Kilobytes of `64kB`, `16MB`, `1GB` or a plain number.
fn parse_size(text: &str) -> Option<usize> {
    let text = text.trim();
    let end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let number: usize = text[..end].parse().ok()?;
    let unit = match text[end..].trim() {
        "" | "kB" => 1,
        "MB" => 1 << 10,
        "GB" => 1 << 20,
        "TB" => 1 << 30,
        _ => return None,
    };
    number.checked_mul(unit)
}

/// Milliseconds of `5s`, `100ms`, `1min` or a plain number.
pub(crate) fn parse_duration(text: &str) -> Option<u64> {
    let text = text.trim();
    let end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let number: u64 = text[..end].parse().ok()?;
    let unit = match text[end..].trim() {
        "" | "ms" => 1,
        "s" => 1000,
        "min" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    number.checked_mul(unit)
}

/// What the settings say that every statement asks for.
#[derive(Clone, Copy)]
pub(crate) struct Flags {
    /// If every statement sees what others have committed before it.
    pub is_read_committed: bool,
    pub is_serializable: bool,
    /// Whether the open transaction must not write, and whether new ones must not.
    pub is_read_only: bool,
    pub are_new_read_only: bool,
    pub has_statement_timeout: bool,
    pub has_lock_timeout: bool,
    /// `work_mem` in bytes.
    pub work_memory: usize,
}

/// The settings that plans depend on.
#[derive(PartialEq)]
pub(crate) struct PlanSettings {
    search_path: String,
    zone: String,
}

pub(crate) struct Session {
    pub id: u32,
    pub user: String,
    pub database: String,
    /// The names of the other databases of a server.
    pub others: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    settings: RefCell<BTreeMap<String, String>>,
    /// Codes and texts of messages for the client that are not errors.
    pub notices: RefCell<Vec<(&'static str, String)>>,
    /// Another number after every change of a setting.
    pub settings_version: Cell<u64>,
    /// `None` after a change until somebody asks.
    flags: Cell<Option<Flags>>,
    plan_settings: RefCell<Option<Arc<PlanSettings>>>,
    first: RefCell<BTreeMap<String, String>>,
    /// Settings that the transaction has changed, with their values before and if that is only for it.
    changed: RefCell<Vec<(String, Option<String>, bool)>>,
    /// Values that `nextval` gave this session, by the number of the sequence.
    current: RefCell<HashMap<u32, i64>>,
    last_sequence: Cell<Option<u32>>,
    /// If the transaction may have advisory locks.
    pub has_locked: Cell<bool>,
    pub triggers: RefCell<CompiledTriggers>,
    /// How foreign keys find rows.
    pub lookups: RefCell<KeptLookups>,
    /// Where the running statement notes what it does, for `EXPLAIN ANALYZE`.
    pub profile: RefCell<Option<Arc<Profile>>>,
    /// What the transaction wants of channels when it commits.
    pub requests: RefCell<Requests>,
    /// If the session listens to channels, or messages wait for it.
    pub is_listening: Cell<bool>,
}

/// How many settings the transaction had changed, and what it had wanted of channels.
pub(crate) type SessionMark = (usize, usize);

impl Session {
    /// How long the settings let a statement wait for locks, or `None` if they say nothing.
    pub fn lock_timeout(&self) -> Option<Duration> {
        if self.flags().has_lock_timeout { self.duration("lock_timeout") } else { None }
    }

    /// A setting that is a time, or `None` if there is no limit.
    pub fn duration(&self, name: &str) -> Option<Duration> {
        if self.is_set_to(name, "0") {
            return None;
        }
        self.setting(name).and_then(|text| parse_duration(&text)).map(Duration::from_millis)
    }

    pub fn notice(&self, code: &'static str, message: impl Into<String>) {
        self.notices.borrow_mut().push((code, message.into()));
    }

    /// To be called when a setting changes.
    fn touch(&self, name: &str) {
        self.settings_version.set(self.settings_version.get() + 1);
        self.flags.set(None);
        if matches!(name, "search_path" | "timezone") {
            *self.plan_settings.borrow_mut() = None;
        }
    }

    pub fn flags(&self) -> Flags {
        if let Some(flags) = self.flags.get() {
            return flags;
        }
        let is_isolation = |level| self.is_set_to("transaction_isolation", level);
        let flags = Flags {
            is_read_committed: is_isolation("read committed") || is_isolation("read uncommitted"),
            is_serializable: is_isolation("serializable"),
            is_read_only: self.is_set_to("transaction_read_only", "on"),
            are_new_read_only: self.is_set_to("default_transaction_read_only", "on"),
            has_statement_timeout: self.duration("statement_timeout").is_some(),
            has_lock_timeout: self.duration("lock_timeout").is_some(),
            work_memory: self.setting("work_mem").and_then(|text| parse_size(&text)).map_or(16 << 20, |kilobytes| kilobytes << 10),
        };
        self.flags.set(Some(flags));
        flags
    }

    pub fn plan_settings(&self) -> Arc<PlanSettings> {
        let read = || {
            let setting = |name| self.setting(name).unwrap_or_default();
            Arc::new(PlanSettings { search_path: setting("search_path"), zone: setting("timezone") })
        };
        self.plan_settings.borrow_mut().get_or_insert_with(read).clone()
    }

    /// If plans made with these settings are good for the session.
    pub fn has_plan_settings(&self, settings: &Arc<PlanSettings>) -> bool {
        let own = self.plan_settings.borrow();
        match &*own {
            Some(own) => Arc::ptr_eq(own, settings) || own == settings,
            None => {
                drop(own);
                self.plan_settings() == *settings
            }
        }
    }

    pub fn new(id: u32) -> Session {
        let settings: BTreeMap<_, _> = SETTINGS.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
        Session {
            id,
            user: "postgres".into(),
            database: "dovetail".into(),
            others: None,
            first: RefCell::new(settings.clone()),
            settings: RefCell::new(settings),
            settings_version: Cell::new(0),
            flags: Cell::new(None),
            plan_settings: RefCell::default(),
            notices: RefCell::default(),
            changed: RefCell::default(),
            current: RefCell::default(),
            last_sequence: Cell::new(None),
            has_locked: Cell::new(false),
            triggers: RefCell::default(),
            lookups: RefCell::default(),
            profile: RefCell::default(),
            requests: RefCell::default(),
            is_listening: Cell::new(false),
        }
    }

    /// The same settings for a query that runs next to the connection.
    pub fn copy(&self) -> Session {
        Session {
            id: self.id,
            user: self.user.clone(),
            database: self.database.clone(),
            others: self.others.clone(),
            settings: self.settings.clone(),
            settings_version: Cell::new(0),
            flags: Cell::new(None),
            plan_settings: RefCell::default(),
            notices: RefCell::default(),
            first: self.first.clone(),
            changed: RefCell::default(),
            current: self.current.clone(),
            last_sequence: self.last_sequence.clone(),
            has_locked: Cell::new(false),
            triggers: RefCell::default(),
            lookups: RefCell::default(),
            profile: RefCell::default(),
            requests: RefCell::default(),
            is_listening: Cell::new(false),
        }
    }

    pub fn setting(&self, name: &str) -> Option<String> {
        self.settings.borrow().get(&name.to_ascii_lowercase()).cloned()
    }

    /// What the texts of the client are in, or `None` for UTF8.
    pub fn charset(&self) -> Option<Charset> {
        Encoding::named(self.settings.borrow().get("client_encoding")?)?.charset()
    }

    /// `name` in small letters.
    pub fn is_set_to(&self, name: &str, value: &str) -> bool {
        self.settings.borrow().get(name).is_some_and(|v| v == value)
    }

    pub fn settings(&self) -> Vec<(String, String)> {
        self.settings.borrow().iter().map(|(n, v)| (n.clone(), v.clone())).collect()
    }

    /// Changes a setting, only until the end of the transaction if `local`. A rollback changes it back in
    /// any case.
    pub fn set(&self, name: &str, value: &str, local: bool) -> Result<()> {
        let name = name.to_ascii_lowercase();
        let value = checked_setting(&name, value)?;
        let before = self.settings.borrow_mut().insert(name.clone(), value);
        self.touch(&name);
        self.changed.borrow_mut().push((name, before, local));
        Ok(())
    }

    /// Sets a setting back to what it was when the session started.
    pub fn reset(&self, name: &str) -> Result<()> {
        let name = name.to_ascii_lowercase();
        let first = self.first.borrow().get(&name).cloned();
        match first {
            Some(value) => self.set(&name, &value, false),
            None if name.contains('.') => {
                self.settings.borrow_mut().remove(&name);
                self.touch(&name);
                Ok(())
            }
            None => Err(unknown_setting(&name)),
        }
    }

    pub fn reset_all(&self) {
        let first = self.first.borrow().clone();
        for (name, _) in self.settings() {
            // The transaction goes on as it is.
            if name.starts_with("transaction_") {
                continue;
            }
            let value = first.get(&name).cloned();
            let before = self.settings.borrow().get(&name).cloned();
            if value != before {
                self.put_back(name.clone(), value);
                self.changed.borrow_mut().push((name, before, false));
            }
        }
    }

    /// Sets what a client wants before its first statement.
    pub fn start_with(&self, name: &str, value: &str) -> Result<()> {
        let name = name.to_ascii_lowercase();
        let value = checked_setting(&name, value)?;
        self.start_as(&name, &value);
        Ok(())
    }

    /// The same for one that a client cannot change.
    pub fn start_as(&self, name: &str, value: &str) {
        self.touch(name);
        self.settings.borrow_mut().insert(name.to_owned(), value.to_owned());
        *self.first.borrow_mut() = self.settings.borrow().clone();
    }

    pub fn end_transaction(&self, committed: bool) {
        for (name, before, local) in self.changed.borrow_mut().drain(..).rev() {
            if local || !committed {
                self.put_back(name, before);
            }
        }
    }

    fn put_back(&self, name: String, before: Option<String>) {
        self.touch(&name);
        match before {
            Some(value) => self.settings.borrow_mut().insert(name, value),
            None => self.settings.borrow_mut().remove(&name),
        };
    }

    /// A point that [`Session::undo_to`] can go back to.
    pub fn mark(&self) -> SessionMark {
        (self.changed.borrow().len(), self.requests.borrow().len())
    }

    pub fn undo_to(&self, (mark, requests): SessionMark) {
        self.requests.borrow_mut().truncate(requests);
        for (name, before, _) in self.changed.borrow_mut().drain(mark..).rev() {
            self.put_back(name, before);
        }
    }

    /// The schema of temporary tables of this session.
    pub fn temporary_schema(&self) -> String {
        format!("{TEMPORARY}{}", self.id)
    }

    /// The schemas in which names without a schema are looked up.
    pub fn search_path(&self) -> Vec<String> {
        let path = self.setting("search_path").unwrap_or_default();
        let part = |s: &str| {
            let s = s.trim();
            match s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                Some("$user") => self.user.clone(),
                Some(quoted) => quoted.replace("\"\"", "\""),
                None => s.to_ascii_lowercase(),
            }
        };
        path.split(',').map(part).filter(|s| !s.is_empty()).collect()
    }
}

/// Temporary tables are in schemas that start like this, one for each session. They are in the catalog of
/// all sessions, so that transactions treat them like others, but neither in the log nor in the file.
pub(crate) const TEMPORARY: &str = "pg_temp_";

pub(crate) fn is_temporary(name: &str) -> bool {
    name.starts_with(TEMPORARY)
}

/// The schema of an object and its name in it.
pub(crate) fn split_name(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("public", name))
}

/// The name of an object in the catalog.
pub(crate) fn full_name(schema: &str, name: &str) -> String {
    if schema == "public" { name.to_owned() } else { format!("{schema}.{name}") }
}

pub(crate) fn no_relation<T>(name: &str) -> Result<T> {
    if name.matches('.').count() > 1 {
        return Err(DovetailError::sql("0A000", format!("cross-database references are not implemented: \"{name}\"")));
    }
    Err(DovetailError::sql("42P01", format!("relation \"{name}\" does not exist")))
}

/// The database as a statement sees it.
pub(crate) struct Context<'a> {
    pub db: &'a Database,
    pub session: &'a Session,
    pub catalog: Arc<Catalog>,
    pub snapshot: Snapshot,
    /// When the transaction started.
    pub now: i64,
    /// The tables that were asked for, with the number of rows that a plan was made for.
    pub used: RefCell<Vec<(u64, Arc<TableEntry>)>>,
    /// The tables that a serializable transaction reads.
    pub reads: Option<RefCell<Vec<Arc<TableEntry>>>>,
    /// The locks of the query.
    held: RefCell<Held>,
    zone: OnceCell<Zone>,
    /// The number for `txid_current()` if the statement only reads, as its snapshot has none.
    txn_id: OnceCell<TxnId>,
}

impl<'a> Context<'a> {
    pub fn new(db: &'a Database, session: &'a Session, catalog: Arc<Catalog>, snapshot: Snapshot, now: i64) -> Self {
        let reads = session.flags().is_serializable.then(RefCell::default);
        Context { db, session, catalog, snapshot, now, used: RefCell::default(), reads, held: RefCell::default(), zone: OnceCell::new(), txn_id: OnceCell::new() }
    }

    pub fn txn_id(&self) -> TxnId {
        match self.snapshot.txn_id {
            0 => *self.txn_id.get_or_init(|| self.db.txn_mgr.reserve_txn_id()),
            id => id,
        }
    }

    /// A type with the labels that it has now.
    pub fn type_now(&self, ty: &SqlType) -> SqlType {
        ty.enumeration().and_then(|_| self.catalog.types.with_oid(ty.oid())).unwrap_or_else(|| ty.clone())
    }

    /// Lets a query lock rows of these tables. [`Context::end`] must follow.
    pub fn allow_locks(&self, tx: &mut Tx, tables: &[Arc<Table>]) -> Result<()> {
        for table in tables.iter().filter(|t| t.handle.is::<TableId>()) {
            let entry = self.entry_of(table)?;
            tx.write_to(self.db, entry)?;
            self.held.borrow_mut().tables.push(entry.table_id());
        }
        Ok(())
    }

    /// Gives the transaction what it has read and locked, also after an error.
    pub fn end(&self, tx: &mut Tx) {
        tx.adopt(self.held.take());
        tx.is_serializable = self.reads.is_some();
        let reads = self.reads.iter().flat_map(|reads| reads.take());
        tx.reads.extend(reads.map(|entry| (entry.table_id(), entry.state.clone())));
    }

    /// The name in the catalog of what `name` stands for, if `exists` knows it.
    pub fn resolve(&self, name: &str, exists: &dyn Fn(&str) -> bool) -> Option<String> {
        if let Some((schema, short)) = name.split_once('.') {
            // `database.schema.name`
            let (schema, short) = match short.split_once('.') {
                Some(rest) if schema == self.session.database => rest,
                _ => (schema, short),
            };
            let schema = if schema == "pg_temp" { self.session.temporary_schema() } else { schema.to_owned() };
            return Some(full_name(&schema, short)).filter(|n| exists(n));
        }
        let own = full_name(&self.session.temporary_schema(), name);
        if exists(&own) {
            return Some(own);
        }
        self.session.search_path().iter().map(|schema| full_name(schema, name)).find(|n| exists(n))
    }

    /// The schema for new objects without one.
    pub fn creation_schema(&self) -> Result<String> {
        let known = |s: &String| s == "public" || self.catalog.schemas.contains_key(s);
        let found = self.session.search_path().into_iter().find(known);
        found.ok_or_else(|| DovetailError::sql("3F000", "no schema has been selected to create in"))
    }

    pub fn find_table(&self, name: &str) -> Option<&Arc<TableEntry>> {
        let name = self.resolve(name, &|n| self.catalog.tables.contains_key(n))?;
        self.catalog.tables.get(&name)
    }

    /// A table that rows can be written to.
    pub fn table(&self, name: &str) -> Result<&Arc<TableEntry>> {
        let entry = self.stored(name)?;
        match entry.materialized {
            Some(_) => Err(DovetailError::sql("42809", format!("cannot change materialized view \"{}\"", split_name(name).1))),
            None => Ok(entry),
        }
    }

    /// A table or materialized view.
    pub fn stored(&self, name: &str) -> Result<&Arc<TableEntry>> {
        match self.find_table(name) {
            Some(entry) => Ok(entry),
            None if self.resolve(name, &|n| self.catalog.views.contains_key(n)).is_some() => {
                Err(DovetailError::sql("55000", format!("cannot change view \"{}\"", split_name(name).1)))
            }
            None if system::relation(self, name)?.is_some() => {
                Err(DovetailError::sql("42501", format!("permission denied: \"{name}\" is a system catalog")))
            }
            None => no_relation(name),
        }
    }

    pub fn sequence(&self, name: &str) -> Option<&Arc<Sequence>> {
        let name = self.resolve(name, &|n| self.catalog.sequences.contains_key(n))?;
        self.catalog.sequences.get(&name)
    }

    pub fn sequence_with_oid(&self, oid: i64) -> Result<&Arc<Sequence>> {
        let found = self.catalog.sequences.values().find(|s| s.oid() == oid);
        found.ok_or_else(|| {
            let name = self.name_of(&SqlType::RegClass, oid);
            DovetailError::sql("42809", format!("\"{name}\" is not a sequence"))
        })
    }

    pub fn plan_table(&self, entry: &Arc<TableEntry>) -> Arc<Table> {
        let table = plan_table(entry);
        self.used.borrow_mut().push((table.rows, entry.clone()));
        if let Some(reads) = &self.reads {
            reads.borrow_mut().push(entry.clone());
        }
        table
    }

    pub fn rules(&self, entry: &Arc<TableEntry>) -> Result<Arc<Rules>> {
        if let Some(rules) = entry.rules.get() {
            return Ok(rules.clone());
        }
        let rules = Arc::new(Rules::new(entry, &plan_table(entry), self)?);
        Ok(entry.rules.get_or_init(|| rules).clone())
    }

    /// The table of a plan.
    pub fn entry_of(&self, table: &Table) -> Result<&Arc<TableEntry>> {
        let entry = self.catalog.by_id.get(&storage_of(table));
        // Another transaction has rewritten or dropped it since.
        let entry = entry.ok_or(DovetailError::StalePlan)?;
        if entry.materialized.as_ref().is_some_and(|m| !m.populated) {
            let name = split_name(entry.name()).1;
            return Err(DovetailError::sql("55000", format!("materialized view \"{name}\" has not been populated")));
        }
        Ok(entry)
    }

    /// How a name must be written so that this session finds it.
    pub fn visible_name(&self, name: &str) -> String {
        let (schema, short) = split_name(name);
        let is_visible = is_temporary(name) || self.resolve(short, &|n| self.catalog.has_relation(n)).as_deref() == Some(name);
        if is_visible { quote_name(short) } else { format!("{}.{}", quote_name(schema), quote_name(short)) }
    }

    pub fn nextval(&self, sequence: &Sequence) -> Result<i64> {
        let n = self.db.next_value(sequence)?;
        self.session.current.borrow_mut().insert(sequence.id, n);
        self.session.last_sequence.set(Some(sequence.id));
        Ok(n)
    }

    pub fn currval(&self, sequence: &Sequence) -> Result<i64> {
        let known = self.session.current.borrow().get(&sequence.id).copied();
        known.ok_or_else(|| {
            let name = split_name(&sequence.name).1;
            DovetailError::sql("55000", format!("currval of sequence \"{name}\" is not yet defined in this session"))
        })
    }

    pub fn lastval(&self) -> Result<i64> {
        let known = self.session.last_sequence.get().and_then(|id| self.session.current.borrow().get(&id).copied());
        known.ok_or_else(|| DovetailError::sql("55000", "lastval is not yet defined in this session"))
    }

    pub fn setval(&self, sequence: &Sequence, n: i64, is_called: bool) -> Result<()> {
        self.db.set_value(sequence, n, is_called)?;
        if is_called {
            self.session.current.borrow_mut().insert(sequence.id, n);
        }
        Ok(())
    }
}

/// Splits `a."B.c"` into its parts, folding those without quotes.
pub(crate) fn parse_name(text: &str) -> Result<String> {
    let invalid = || DovetailError::sql("42602", "invalid name syntax");
    let mut parts = vec![String::new()];
    let mut chars = text.trim().chars().peekable();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        let part = parts.last_mut().ok_or_else(invalid)?;
        match c {
            '"' if in_quotes && chars.peek() == Some(&'"') => part.push(chars.next().unwrap_or('"')),
            '"' => in_quotes = !in_quotes,
            '.' if !in_quotes => parts.push(String::new()),
            c if in_quotes => part.push(c),
            c if c.is_whitespace() => return Err(invalid()),
            c => part.extend(c.to_lowercase()),
        }
    }
    if in_quotes || parts.iter().any(String::is_empty) {
        return Err(invalid());
    }
    Ok(match &parts[..] {
        [name] => name.clone(),
        // `public` is kept, because the name without it may stand for something else.
        [schema, name] => format!("{schema}.{name}"),
        // The first part is the name of the database.
        [_, schema, name] => format!("{schema}.{name}"),
        _ => return Err(invalid()),
    })
}

impl Names for Context<'_> {
    fn zone(&self) -> &Zone {
        let named = || self.session.setting("timezone").and_then(|name| Zone::named(&name));
        self.zone.get_or_init(|| named().unwrap_or_else(|| Zone::utc().clone()))
    }

    fn now(&self) -> i64 {
        self.now
    }

    fn dict(&self) -> &JsonKeyDict {
        &self.db.json_dict
    }

    fn name_of(&self, ty: &SqlType, oid: i64) -> String {
        let found = match ty {
            // The tables of pg_catalog are visible in every search path.
            SqlType::RegClass => system::relation_name(self, oid).map(|name| match oid < crate::catalog::FIRST_OID {
                true if !name.contains('.') => quote_name(&name),
                _ => self.visible_name(&name),
            }),
            SqlType::RegType => match SqlType::from_oid(oid as i32, -1) {
                Some(ty) => Some(ty.to_string()),
                None if self.catalog.types.with_oid(oid as i32).is_some() => self.catalog.types.with_oid(oid as i32).map(|ty| {
                    // Without the schema if the search path finds it.
                    let name = ty.enumeration().map_or("", |own| &own.name[..]);
                    let short = split_name(name).1;
                    let is_visible = self.resolve(short, &|n| self.catalog.types.contains(n)).as_deref() == Some(name);
                    let shown = if is_visible { crate::catalog::quote_name(short) } else { crate::catalog::written(name) };
                    if ty.item().is_some() { shown + "[]" } else { shown }
                }),
                None => match system::relation_of_type(self, oid) {
                    Some((name, is_array)) => Some(self.visible_name(&name) + if is_array { "[]" } else { "" }),
                    None => system::type_name(oid).map(str::to_owned),
                },
            },
            SqlType::RegNamespace => system::schema_name(self, oid).map(|name| quote_name(&name)),
            SqlType::RegProc => system::function_name(oid).map(str::to_owned),
            SqlType::RegRole => system::role_name(self, oid).map(|name| quote_name(&name)),
            SqlType::RegConfig => Config::of_oid(oid).ok().map(|c| c.name().to_owned()),
            _ => None,
        };
        // PostgreSQL also writes 0 as a dash.
        found.unwrap_or_else(|| if oid == 0 { "-".into() } else { oid.to_string() })
    }

    fn oid_of(&self, ty: &SqlType, name: &str) -> Result<i64> {
        if let Ok(oid) = name.trim().parse::<u32>() {
            return Ok(oid as i64);
        }
        if name.trim() == "-" {
            return Ok(0);
        }
        let missing = |code, what: &str| Err(DovetailError::sql(code, format!("{what} \"{name}\" does not exist")));
        match ty {
            SqlType::RegClass => {
                let parsed = parse_name(name)?;
                system::relation_oid(self, &parsed).map_or_else(|| no_relation(&parsed), Ok)
            }
            SqlType::RegType => match dovetail_sql::parse_type_sql(name).and_then(|ty| self.known_type(&ty)) {
                Ok(ty) => Ok(ty.oid() as i64),
                Err(e) if e.sqlstate() == "42601" => Err(e),
                // The catalogs know some types that no column can have.
                Err(_) => match system::type_oid(split_name(&parse_name(name)?).1) {
                    Some(oid) => Ok(oid),
                    None => missing("42704", "type"),
                },
            },
            SqlType::RegProc => match system::functions(name.trim())[..] {
                [oid] => Ok(oid),
                [] => missing("42883", "function"),
                _ => Err(DovetailError::sql("42725", format!("more than one function named \"{name}\""))),
            },
            SqlType::RegNamespace => system::schema_oid(self, &parse_name(name)?).map_or_else(|| missing("3F000", "schema"), Ok),
            SqlType::RegRole => system::role_oid(self, &parse_name(name)?).map_or_else(|| missing("42704", "role"), Ok),
            SqlType::RegConfig => Ok(Config::named(&parse_name(name)?)?.oid()),
            _ => missing("42883", "function"),
        }
    }
}

impl QueryDatabase for Context<'_> {
    fn relation(&self, name: &str) -> Result<Option<Relation>> {
        let exists = |n: &str| self.catalog.tables.contains_key(n) || self.catalog.views.contains_key(n);
        if let Some(found) = self.resolve(name, &exists) {
            if let Some(entry) = self.catalog.tables.get(&found) {
                return Ok(Some(Relation::Table(self.plan_table(entry))));
            }
            if let Some(view) = self.catalog.views.get(&found) {
                return Ok(Some(Relation::View { columns: view.columns.clone(), query: view.query.clone(), check: view.check }));
            }
        }
        system::relation(self, name)
    }

    fn scan(&self, request: &ScanRequest, row: &mut Row, filter: &mut dyn FnMut(&Row) -> Result<bool>, emit: Emit) -> Result<()> {
        if request.table.handle.is::<TableId>() {
            let entry = self.entry_of(request.table)?;
            return self.db.scan_table(entry, &self.snapshot, request, row, filter, emit);
        }
        for found in system::rows(self, request.table)? {
            dovetail_common::check_query_canceled()?;
            for c in request.columns {
                row[request.offset + c] = found[*c].clone();
            }
            if filter(row)? && !emit(row)? {
                break;
            }
        }
        Ok(())
    }

    fn next_in_index(&self, table: &Table, group: &IndexGroup, count: usize, most: usize) -> Result<IndexStep> {
        self.db.next_in_index(self.entry_of(table)?, group, count, most)
    }

    fn nulls_in_index(&self, table: &Table, index: usize, equal: &[Value], end: Option<&[u8]>, count: usize) -> Result<Option<NullRows>> {
        self.db.nulls_in_index(table, self.entry_of(table)?, &self.snapshot, index, equal, end, count)
    }

    fn groups_in_index(&self, table: &Table, index: usize, count: usize, give: &mut dyn FnMut(&[Value], i64) -> Result<()>) -> Result<bool> {
        if !table.handle.is::<TableId>() {
            return Ok(false);
        }
        self.db.groups_in_index(table, self.entry_of(table)?, &self.snapshot, index, count, give)
    }

    fn add_up(&self, request: &TotalsRequest, totals: &mut [Totals]) -> Result<Option<i64>> {
        if !request.table.handle.is::<TableId>() {
            return Ok(None);
        }
        self.db.add_up(self.entry_of(request.table)?, &self.snapshot, request, totals)
    }

    fn running_statements(&self) -> usize {
        crate::op_gate::running_statements()
    }

    fn split<'s>(&'s self, table: &Table, access: &Access<Value>, count: usize) -> Result<Vec<Box<dyn QueryDatabase + Send + 's>>> {
        if !table.handle.is::<TableId>() {
            return Ok(vec![]);
        }
        let entry = self.entry_of(table)?;
        let parts = self.db.split_table(entry, access, count)?;
        let part = |(start, end)| -> Box<dyn QueryDatabase + Send + 's> {
            Box::new(Part { db: self.db, entry, snapshot: &self.snapshot, zone: self.zone().clone(), now: self.now, start, end })
        };
        Ok(parts.into_iter().map(part).collect())
    }

    fn system(&self, name: &str, args: &[Value]) -> Result<Value> {
        system::call(self, name, args)
    }

    fn type_named(&self, name: &str) -> Result<SqlType> {
        let types = &self.catalog.types;
        let find = |name: &str| self.resolve(name, &|n| types.contains(n)).and_then(|n| types.get(&n)).map(|t| SqlType::Enum(t.clone()));
        let array = || {
            let (schema, short) = name.rsplit_once('.').map_or((None, name), |(schema, short)| (Some(schema), short));
            let item = short.strip_prefix('_')?;
            let item = find(&schema.map_or(item.to_owned(), |schema| format!("{schema}.{item}")))?;
            Some(SqlType::Array(Box::new(item)))
        };
        let found = types.pinned(name).or_else(|| find(name)).or_else(array);
        found.ok_or_else(|| match name.split_once('.') {
            Some((schema, _)) if system::schema_oid(self, schema).is_none() => {
                DovetailError::sql("3F000", format!("schema \"{schema}\" does not exist"))
            }
            _ if self.find_table(name).is_some() => DovetailError::unsupported("the row type of a table here"),
            _ => DovetailError::sql("42704", format!("type \"{name}\" does not exist")),
        })
    }

    fn profile(&self) -> Option<Arc<Profile>> {
        self.session.profile.borrow().clone()
    }

    fn work_memory(&self) -> usize {
        self.session.flags().work_memory
    }

    fn transaction_time(&self) -> i64 {
        self.now
    }

    fn target(&self, name: &str) -> Result<TargetTable> {
        let entry = self.table(name)?;
        let primary_key = entry.primary_key().map(|(c, _)| c.name.clone());
        Ok(TargetTable { table: self.plan_table(entry), rules: self.rules(entry)?.columns.clone(), primary_key })
    }

    fn lock_row(&self, locked: &LockedTable, key: i64) -> Result<bool> {
        if !locked.table.handle.is::<TableId>() {
            return Ok(true);
        }
        let entry = self.entry_of(&locked.table)?;
        let mut held = self.held.borrow_mut();
        if !held.tables.contains(&entry.table_id()) {
            return Err(DovetailError::unsupported(format!("{} here", locked.lock.sql())));
        }
        match held.lock(self.db, entry, encode_i64_key(key), self.snapshot, locked.lock) {
            Err(e) if e.sqlstate() == "40001" => match (locked.wait, take_blocker()) {
                (LockWait::SkipLocked, Some(_)) => Ok(false),
                (LockWait::NoWait, Some(_)) => {
                    let name = split_name(entry.name()).1;
                    Err(DovetailError::sql("55P03", format!("could not obtain lock on row in relation \"{name}\"")))
                }
                (_, blocker) => {
                    blocker.into_iter().for_each(note_blocker);
                    Err(e)
                }
            },
            result => result.map(|_| true),
        }
    }
}

/// Values of a sequence that one record of the log covers at most.
const MAX_LOGGED: i64 = 8192;

impl Database {
    /// The next value of a sequence. A crash may skip values, but never gives one out twice.
    pub(crate) fn next_value(&self, sequence: &Sequence) -> Result<i64> {
        self.ensure_writable()?;
        // A checkpoint stores where the sequence is and empties the log.
        let _gate = self.checkpoint_gate.read().unwrap();
        let mut at = sequence.state.lock().unwrap();
        let n = sequence.next(&at)?;
        if at.logged == 0 && !is_temporary(&sequence.name) {
            let ahead = (at.batch * 2).clamp(crate::catalog::SEQUENCE_LOG_VALUES, MAX_LOGGED);
            let covered = sequence.covered(&Position { last: n, is_called: true, logged: ahead, batch: 0 });
            self.log_change(&Change::Sequence { id: sequence.id, last: covered.last, is_called: true })?;
            (at.logged, at.batch) = (ahead, ahead);
        } else {
            at.logged = (at.logged - 1).max(0);
        }
        (at.last, at.is_called) = (n, true);
        Ok(n)
    }

    pub(crate) fn set_value(&self, sequence: &Sequence, n: i64, is_called: bool) -> Result<()> {
        self.ensure_writable()?;
        if !(sequence.min..=sequence.max).contains(&n) {
            let (name, min, max) = (split_name(&sequence.name).1, sequence.min, sequence.max);
            return Err(DovetailError::sql("22003", format!("setval: value {n} is out of bounds for sequence \"{name}\" ({min}..{max})")));
        }
        let _gate = self.checkpoint_gate.read().unwrap();
        let mut at = sequence.state.lock().unwrap();
        if !is_temporary(&sequence.name) {
            self.log_change(&Change::Sequence { id: sequence.id, last: n, is_called })?;
        }
        *at = Position { last: n, is_called, logged: 0, batch: 0 };
        Ok(())
    }

    /// The catalog for a statement of a transaction that began with `begun_with`: the committed one, but
    /// with tables as they were if others have rewritten them since, because the transaction does not see
    /// the new rows.
    pub(crate) fn catalog_since(&self, begun_with: &Arc<Catalog>) -> Arc<Catalog> {
        let now = self.catalog();
        if Arc::ptr_eq(&now, begun_with) {
            return now;
        }
        let rewritten = rewritten_tables(begun_with, &now);
        if rewritten.is_empty() {
            return now;
        }
        let mut merged = (*now).clone();
        for old in rewritten {
            if let Some(new) = now.table_with_id(old.id) {
                merged.tables.remove(new.name());
                merged.by_id.remove(&new.table_id());
            }
            merged.tables.insert(old.name().to_owned(), old.clone());
            merged.by_id.insert(old.table_id(), old.clone());
        }
        // The same tables again give the same plans.
        merged.version = now.version;
        Arc::new(merged)
    }
}

/// Tables of `old` that have other storage in `new`.
pub(crate) fn rewritten_tables<'c>(old: &'c Catalog, new: &Catalog) -> Vec<&'c Arc<TableEntry>> {
    let same: HashSet<TableId> = new.by_id.keys().copied().collect();
    let gone = old.tables.values().filter(|t| !same.contains(&t.table_id()));
    gone.filter(|t| new.table_with_id(t.id).is_some()).collect()
}

/// Whether plans that use these tables are still good ones.
pub(crate) fn are_current(used: &[(u64, Arc<TableEntry>)]) -> bool {
    used.iter().all(|(rows, entry)| !crate::rules::has_changed(*rows, entry.state.rows.load(Ordering::Relaxed).max(0) as u64))
}
