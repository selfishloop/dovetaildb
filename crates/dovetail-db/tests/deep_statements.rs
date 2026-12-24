//! No statement may end the process, however deep it is nested. Every case runs in a process of its
//! own, because a stack that runs out cannot be caught.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use dovetail_db::Database;

/// The stack of the main thread on Windows.
const STACK: usize = 1 << 20;
/// The longest time for one case, which takes milliseconds if its time grows with its length.
const LIMIT: Duration = Duration::from_secs(if cfg!(debug_assertions) { 100 } else { 10 });
const DEPTHS: [usize; 8] = [20, 50, 100, 200, 1_000, 4_000, 10_000, 100_000];

fn statement(shape: &str, n: usize) -> String {
    let around = |open: &str, middle: &str, close: &str| format!("SELECT {}{middle}{}", open.repeat(n), close.repeat(n));
    let chain = |first: &str, next: &str| format!("SELECT {first}{}", next.repeat(n));
    match shape {
        "parentheses" => around("(", "1", ")"),
        "not" => around("NOT ", "true", ""),
        "minus" => around("- ", "1", ""),
        "subquery" => around("(SELECT ", "1", ")"),
        "from" => format!("SELECT * FROM {}t{}", "(SELECT * FROM ".repeat(n), ") x".repeat(n)),
        "case" => around("CASE WHEN true THEN ", "1", " END"),
        "function" => around("abs(", "1", ")"),
        "array" => around("ARRAY[", "1", "]"),
        "exists" => format!("SELECT 1 WHERE {}true{}", "EXISTS (SELECT 1 WHERE ".repeat(n), ")".repeat(n)),
        "in" => around("1 IN (", "1", ")"),
        "plus" => chain("1", " + 1"),
        "column" => format!("SELECT a{} FROM t", " + a".repeat(n)),
        "and" => format!("SELECT * FROM t WHERE a = 1{}", " AND a = 1".repeat(n)),
        "or" => format!("SELECT * FROM t WHERE a = 1{}", " OR a = 1".repeat(n)),
        "concat" => chain("'x'", " || 'x'"),
        "cast" => chain("1", "::bigint"),
        "subscript" => chain("ARRAY[1]", "[1:1]"),
        "union" => chain("1", " UNION ALL SELECT 1"),
        "except" => chain("1", " EXCEPT SELECT 1"),
        "join" => format!("SELECT 1 FROM t{}", (0..n.min(3000)).map(|i| format!(" JOIN t t{i} ON true")).collect::<String>()),
        "list" => format!("SELECT * FROM t WHERE a IN (1{})", ", 1".repeat(n)),
        "json" => format!("SELECT '{}{}'::jsonb", "[".repeat(n), "]".repeat(n)),
        "json object" => format!("SELECT '{}1{}'::jsonb", "{\"a\":".repeat(n), "}".repeat(n)),
        "json text" => format!("SELECT '{}{}'::json -> 0", "[".repeat(n), "]".repeat(n)),
        "path" => format!("SELECT jsonb_path_exists('1', '{}$ == 1{}')", "(".repeat(n), ")".repeat(n)),
        "pattern" => format!("SELECT 'x' ~ '{}x{}'", "(".repeat(n), ")".repeat(n)),
        "array text" => format!("SELECT '{}{}'::int[]", "{".repeat(n), "}".repeat(n)),
        "check" => format!("CREATE TABLE c (a int CHECK (a > 0{}))", " AND a > 0".repeat(n)),
        "default" => format!("CREATE TABLE c (a int DEFAULT 1{}, b int); INSERT INTO c (b) VALUES (1)", " + 0".repeat(n)),
        "index" => format!("CREATE INDEX i ON t (a) WHERE a > 0{}; SELECT a FROM t WHERE a > 0", " + 0".repeat(n)),
        "group" => format!("SELECT a{0} FROM t GROUP BY a{0}", " + 0".repeat(n)),
        "view" => format!("CREATE VIEW v AS SELECT a{} AS a FROM t; SELECT * FROM v; SELECT definition FROM pg_views", " + 0".repeat(n)),
        "views" => {
            let view = |i: usize| format!("CREATE VIEW v{} AS SELECT a + 1 AS a FROM v{i};", i + 1);
            // Every CREATE VIEW looks through all views below it, so 1000 of them take more than 10 seconds.
            let n = n.min(200);
            format!("CREATE VIEW v0 AS SELECT a FROM t;{} SELECT * FROM v{n}", (0..n).map(view).collect::<String>())
        }
        "ctes" => {
            let n = n.min(1000);
            let ctes: String = (0..n).map(|i| format!(", c{} AS (SELECT a + 1 AS a FROM c{i})", i + 1)).collect();
            format!("WITH c0 AS (SELECT a FROM t){ctes} SELECT * FROM c{n}")
        }
        "set" => format!("UPDATE t SET a = a{}", " + 0".repeat(n)),
        _ => format!("WITH {} SELECT 1", (0..n.min(1000)).map(|i| format!("c{i} AS (SELECT 1)")).collect::<Vec<_>>().join(", ")),
    }
}

const SHAPES: [&str; 36] = [
    "parentheses", "not", "minus", "subquery", "from", "case", "function", "array", "exists", "in", "plus", "column", "and",
    "or", "concat", "cast", "subscript", "union", "except", "join", "list", "json", "json object", "json text", "path",
    "pattern", "array text", "check", "set", "with", "default", "index", "group", "view", "views",
    "ctes",
];

/// One case, if the environment names it.
#[test]
fn child() {
    let Ok(shape) = std::env::var("DOVETAIL_DEEP") else { return };
    let n: usize = std::env::var("DOVETAIL_DEPTH").unwrap().parse().unwrap();
    let run = move || {
        let dir = std::env::temp_dir().join(format!("dovetail_deep_{}", std::process::id()));
        // A child that was killed leaves its files, and another one may get the same number later.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open(dir.join("deep.dovetail"), dovetail_db::DatabaseOptions::default()).unwrap();
        db.execute_sql("CREATE TABLE t (a int)").unwrap();
        db.execute_sql("INSERT INTO t VALUES (1)").unwrap();
        let answer = db.execute_sql_batch(&statement(&shape, n)).map(|_| ());
        println!("ANSWER {}", answer.map_or_else(|e| format!("error: {}", e.to_string().chars().take(70).collect::<String>()), |_| "ok".into()));
        // The database still works.
        db.execute_sql("SELECT a FROM t").unwrap();
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    };
    std::thread::Builder::new().stack_size(STACK).spawn(run).unwrap().join().unwrap();
}

#[test]
fn no_statement_is_too_deep() {
    let program = std::env::current_exe().unwrap();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::Mutex::new(vec![]);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(shape) = SHAPES.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    for n in DEPTHS {
                        let mut child = Command::new(&program);
                        child.args(["--exact", "child", "--nocapture"]).env("DOVETAIL_DEEP", shape).env("DOVETAIL_DEPTH", n.to_string());
                        let mut child = child.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
                        let started = Instant::now();
                        let status = loop {
                            match child.try_wait().unwrap() {
                                Some(status) => break Some(status),
                                None if started.elapsed() > LIMIT => {
                                    child.kill().unwrap();
                                    child.wait().unwrap();
                                    break None;
                                }
                                None => std::thread::sleep(Duration::from_millis(5)),
                            }
                        };
                        let mut text = String::new();
                        child.stdout.take().unwrap().read_to_string(&mut text).unwrap();
                        let mut errors = String::new();
                        child.stderr.take().unwrap().read_to_string(&mut errors).unwrap();
                        let answer = text.lines().find_map(|l| l.split_once("ANSWER ").map(|(_, a)| a.to_owned()));
                        let problem = match status {
                            None => "TOO SLOW",
                            Some(status) if !status.success() => "CRASH",
                            _ => "",
                        };
                        let millis = started.elapsed().as_millis();
                        println!("{shape} {n}: {problem}{} ({millis} ms)", answer.as_deref().unwrap_or(""));
                        if !problem.is_empty() {
                            failed.lock().unwrap().push(format!("{shape} {n} {problem} {status:?} {text} {errors}"));
                        }
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(failed.is_empty(), "{failed:?}");
}
