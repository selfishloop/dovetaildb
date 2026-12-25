//! The databases of a server. The one with which it was started has every name that no other one has.
//! Those of `CREATE DATABASE` are files in a folder next to it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use dovetail_common::{DovetailError, Result};
use dovetail_db::Database;

/// How long `DROP DATABASE` waits until nobody uses the database any more, as in PostgreSQL.
const PATIENCE: Duration = Duration::from_secs(5);

pub struct Databases {
    main: Arc<Database>,
    folder: PathBuf,
    /// Those that somebody has used. They stay open until the server ends.
    open: Mutex<HashMap<String, Arc<Database>>>,
    /// Names under which clients have used the main one, which must not turn into another database.
    main_names: Mutex<HashSet<String>>,
}

fn fail<T>(code: &'static str, message: String) -> Result<T> {
    Err(DovetailError::sql(code, message))
}

/// The name of the file. Some systems do not tell large letters from small ones.
fn encoded(name: &str) -> String {
    let mut file = String::new();
    for byte in name.bytes() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' => file.push(byte as char),
            _ => file.push_str(&format!("%{byte:02X}")),
        }
    }
    file + ".dtdb"
}

fn decoded(file: &str) -> Option<String> {
    let mut rest = file.strip_suffix(".dtdb")?.as_bytes();
    let mut name = vec![];
    while let Some((&byte, more)) = rest.split_first() {
        rest = more;
        if byte == b'%' {
            let code = std::str::from_utf8(rest.get(..2)?).ok()?;
            name.push(u8::from_str_radix(code, 16).ok()?);
            rest = &rest[2..];
        } else {
            name.push(byte);
        }
    }
    String::from_utf8(name).ok()
}

impl Databases {
    pub fn new(main: Arc<Database>) -> Databases {
        let mut folder = main.path().as_os_str().to_owned();
        folder.push(".databases");
        Databases { main, folder: folder.into(), open: Mutex::default(), main_names: Mutex::default() }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<Database>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn exists(&self, name: &str) -> bool {
        self.folder.join(encoded(name)).exists()
    }

    fn is_main(&self, name: &str) -> bool {
        self.main_names.lock().unwrap_or_else(|e| e.into_inner()).contains(name)
    }

    /// The database for a client that asks for this name.
    pub fn find(&self, name: &str) -> Result<Arc<Database>> {
        let mut open = self.lock();
        if let Some(db) = open.get(name) {
            return Ok(db.clone());
        }
        if !self.exists(name) {
            self.main_names.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_owned());
            return Ok(self.main.clone());
        }
        let db = Arc::new(Database::open(self.folder.join(encoded(name)), self.main.options().clone())?);
        open.insert(name.to_owned(), db.clone());
        Ok(db)
    }

    /// The names of those that `CREATE DATABASE` has made.
    pub fn names(&self) -> Vec<String> {
        let files = std::fs::read_dir(&self.folder).into_iter().flatten().flatten();
        let mut names: Vec<String> = files.filter_map(|f| decoded(f.file_name().to_str()?)).collect();
        names.sort();
        names
    }

    pub fn create(&self, name: &str) -> Result<()> {
        if self.main.is_read_only() {
            return fail("25006", "cannot execute CREATE DATABASE in a read-only transaction".into());
        }
        if name.is_empty() || name.len() > 63 {
            return fail("42602", format!("invalid database name \"{name}\""));
        }
        let mut open = self.lock();
        if self.is_main(name) || self.exists(name) {
            return fail("42P04", format!("database \"{name}\" already exists"));
        }
        std::fs::create_dir_all(&self.folder)?;
        let path = self.folder.join(encoded(name));
        match Database::open(&path, self.main.options().clone()) {
            Ok(db) => drop(open.insert(name.to_owned(), Arc::new(db))),
            Err(e) => {
                let _ = remove_files(&path);
                return Err(e);
            }
        }
        Ok(())
    }

    /// `own` is the name of the database of the client. The result is false if there is none and `if_exists` allows it.
    pub fn remove(&self, name: &str, if_exists: bool, own: &str) -> Result<bool> {
        if self.main.is_read_only() {
            return fail("25006", "cannot execute DROP DATABASE in a read-only transaction".into());
        }
        if name == own {
            return fail("55006", "cannot drop the currently open database".into());
        }
        if self.is_main(name) {
            return fail("0A000", format!("database \"{name}\" is the one with which the server was started"));
        }
        let start = Instant::now();
        loop {
            let mut open = self.lock();
            if !self.exists(name) {
                return if if_exists { Ok(false) } else { fail("3D000", format!("database \"{name}\" does not exist")) };
            }
            // Nobody gets it while the lock is held.
            if open.get(name).is_none_or(|db| Arc::strong_count(db) == 1) {
                drop(open.remove(name));
                remove_files(&self.folder.join(encoded(name)))?;
                return Ok(true);
            }
            drop(open);
            if start.elapsed() > PATIENCE {
                return fail("55006", format!("database \"{name}\" is being accessed by other users"));
            }
            dovetail_common::check_query_canceled()?;
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Removes the files of a database that is closed. The database itself is last, so that what is left
/// after a crash can still be dropped.
fn remove_files(path: &std::path::Path) -> std::io::Result<()> {
    for end in [".dtwal", ".dtdwb", ".dtspill", ".dtspill2", ".lock", ""] {
        let mut file = path.as_os_str().to_owned();
        file.push(end);
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_files() {
        for name in ["shop", "Shop", "a b/../c", "prisma_migrate_shadow_db_eae2-4b", "çok"] {
            let file = encoded(name);
            assert!(!file.contains(['/', '\\', ' ']) && file.to_ascii_lowercase().trim_end_matches(".dtdb").is_ascii(), "{file}");
            assert_eq!(decoded(&file).as_deref(), Some(name));
        }
        assert_ne!(encoded("shop"), encoded("Shop").to_ascii_lowercase());
        assert_eq!(decoded("shop.dtdb.dtwal"), None);
    }
}
