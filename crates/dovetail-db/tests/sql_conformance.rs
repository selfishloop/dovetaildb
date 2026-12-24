//! Runs the SQL in `dovetail-pgwire/tests/sql/*.txt` in the database itself and compares every result
//! with what PostgreSQL 18 gave. See `dovetail-pgwire/tests/sql_conformance.rs` for the form of the
//! files; the environment variables are the same, but nothing is recorded here.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dovetail_common::{Result, SqlType, Value};
use dovetail_db::{Args, Connection, Database, DatabaseOptions, Sink};
use dovetail_query::cast::{value_text, Names};

#[derive(Default)]
struct Lines {
    columns: Option<Vec<SqlType>>,
    rows: Vec<String>,
}

impl Sink for Lines {
    fn start(&mut self, columns: &[(String, SqlType)]) -> Result<()> {
        self.columns = Some(columns.iter().map(|c| c.1.clone()).collect());
        Ok(())
    }

    fn row(&mut self, row: &mut Vec<Value>, names: &dyn Names) -> Result<bool> {
        let text = |(value, ty): (&Value, &SqlType)| match value {
            Value::Null => "NULL".to_owned(),
            value => value_text(value, ty, names).replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r"),
        };
        let cells: Vec<_> = row.iter().zip(self.columns.as_deref().unwrap_or_default()).map(text).collect();
        self.rows.push(cells.join(","));
        Ok(true)
    }
}

/// The result of all statements of a case and the types of the last one with rows.
fn run_case(c: &mut Connection, case: &str) -> (String, String) {
    let (mut results, mut types) = (vec![], String::new());
    for sql in case.split(" ;; ") {
        let mut lines = Lines::default();
        let result = c.prepare(sql).and_then(|p| c.run(&p, Args::Values(&[]), &mut lines).map(|count| p.stmt.command_tag(count)));
        match (result, lines.columns) {
            (Err(e), _) => {
                results.push(format!("!{}", e.sqlstate()));
                break;
            }
            (Ok(_), Some(columns)) => {
                if !sql.to_ascii_lowercase().contains("order by") {
                    lines.rows.sort();
                }
                results.push(format!("({})", lines.rows.join("|")));
                types = columns.iter().map(|t| if t.oid() < 16384 { t.oid().to_string() } else { "own".to_owned() }).collect::<Vec<_>>().join(",");
            }
            (Ok(tag), None) => results.push(tag),
        }
    }
    if c.in_transaction() {
        c.rollback().unwrap();
    }
    (results.join(" ;; "), types)
}

fn without_code(result: &str) -> &str {
    result.rfind('!').map_or(result, |at| &result[..=at])
}

fn is_case(line: &str) -> bool {
    !(line.is_empty() || line.starts_with(['#', '=', ':', '~']) || line.starts_with("setup "))
}

#[derive(Default)]
struct Outcome {
    ran: BTreeSet<String>,
    failed: BTreeSet<String>,
    report: String,
    summary: Vec<String>,
}

fn run_file(path: &Path, outcome: &Mutex<Outcome>) {
    let name = path.file_stem().unwrap().to_string_lossy().into_owned();
    let text = std::fs::read_to_string(path).unwrap().replace('\r', "");
    let dir = std::env::temp_dir().join(format!("dovetail_embedded_sql_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("t.dtdb"), DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db.clone());
    for sql in text.lines().filter_map(|l| l.strip_prefix("setup ")) {
        c.execute_sql(sql).unwrap_or_else(|e| panic!("{name}: {sql}: {e}"));
    }
    let lines: Vec<&str> = text.lines().collect();
    let (mut own, mut total, mut wrong) = (Outcome::default(), 0, [0; 3]);
    for (i, case) in lines.iter().enumerate().filter(|(_, l)| is_case(l)) {
        let (got, got_types) = catch_unwind(AssertUnwindSafe(|| run_case(&mut c, case))).unwrap_or_else(|_| {
            c = Connection::new(db.clone());
            ("PANIC".into(), String::new())
        });
        let Some(want) = lines.get(i + 1).and_then(|l| l.strip_prefix("= ")) else { continue };
        let types = lines.get(i + 2).and_then(|l| l.strip_prefix(": ")).unwrap_or("");
        total += 1;
        let kind = match () {
            _ if without_code(&got) != without_code(want) => 0,
            _ if got != want => 1,
            _ if got_types != types => 2,
            _ => 3,
        };
        for (k, label) in ["result", "code", "type"].iter().enumerate() {
            own.ran.insert(format!("{name} {label} {case}"));
            if k == kind {
                wrong[k] += 1;
                own.failed.insert(format!("{name} {label} {case}"));
                writeln!(own.report, "{name} {label} {case}\n    want {want}  [{types}]\n    got  {got}  [{got_types}]").unwrap();
            }
        }
    }
    drop(c);
    drop(db);
    std::fs::remove_dir_all(&dir).ok();
    let [results, codes, wrong_types] = wrong;
    let mut all = outcome.lock().unwrap();
    all.summary.push(format!("{name:28} {total:5} cases, wrong: {results:5} results, {codes:5} error codes, {wrong_types:5} types"));
    all.ran.append(&mut own.ran);
    all.failed.append(&mut own.failed);
    all.report.push_str(&own.report);
}

#[test]
fn results_match_postgresql() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let only = std::env::var("DOVETAIL_SQL_ONLY").unwrap_or_default();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join("../dovetail-pgwire/tests/sql")).unwrap().map(|e| e.unwrap().path()).collect();
    files.retain(|p| p.extension().is_some_and(|e| e == "txt") && !p.ends_with("known_failures.txt") && p.to_string_lossy().contains(&only));
    files.sort();
    let known_path = dir.join("tests/sql_known_failures.txt");
    let mut known: BTreeSet<String> = std::fs::read_to_string(&known_path).unwrap_or_default().lines().map(str::to_owned).collect();
    if cfg!(windows) {
        // The last digit of some functions is another one in the mathematical library of Windows.
        known.extend(include_str!("../../dovetail-pgwire/tests/sql_windows_failures.txt").lines().map(str::to_owned));
    }

    let (outcome, next) = (Mutex::new(Outcome::default()), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            // Deep expressions need more than the usual 2 MB in a build without optimization.
            let work = || while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) { run_file(file, &outcome) };
            std::thread::Builder::new().stack_size(16 << 20).spawn_scoped(scope, work).unwrap();
        }
    });
    let mut all = outcome.into_inner().unwrap();
    all.summary.sort();
    println!("{}\n{} of {} cases do not match", all.summary.join("\n"), all.failed.len(), all.ran.len() / 3);
    if let Some(file) = std::env::var_os("DOVETAIL_SQL_REPORT") {
        std::fs::write(file, &all.report).unwrap();
    }
    if std::env::var_os("DOVETAIL_SQL_UPDATE").is_some() {
        let keep = known.iter().filter(|k| !all.ran.contains(*k));
        let list: BTreeSet<&String> = keep.chain(&all.failed).collect();
        std::fs::write(&known_path, list.into_iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        return;
    }
    let new: Vec<_> = all.failed.difference(&known).take(50).collect();
    assert!(new.is_empty(), "these do not match PostgreSQL anymore: {new:#?}");
    let fixed: Vec<_> = known.iter().filter(|k| all.ran.contains(*k) && !all.failed.contains(*k)).take(50).collect();
    assert!(fixed.is_empty(), "these match now; remove them from the list: {fixed:#?}");
}
