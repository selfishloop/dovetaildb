//! Files of an earlier version are read and changed, and are marked so that the earlier version, which
//! does not know narrow rows, refuses them.

use std::path::PathBuf;
use std::sync::Arc;

use dovetail_common::{crc32c, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};

const SLOT: usize = 8192;

fn versions(path: &PathBuf) -> Vec<u32> {
    let file = std::fs::read(path).unwrap();
    [0, SLOT].iter().map(|at| u32::from_le_bytes(file[at + 12..at + 16].try_into().unwrap())).collect()
}

fn set_version(path: &PathBuf, slot: usize, version: u32) {
    let mut file = std::fs::read(path).unwrap();
    let header = &mut file[slot * SLOT..(slot + 1) * SLOT];
    header[12..16].copy_from_slice(&version.to_le_bytes());
    let sum = crc32c(&header[4..]);
    header[..4].copy_from_slice(&sum.to_le_bytes());
    std::fs::write(path, file).unwrap();
}

#[test]
fn an_opened_file_is_not_for_earlier_versions_anymore() {
    let dir = std::env::temp_dir().join(format!("dovetail_file_versions_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.dtdb");
    let open = || Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    {
        let mut c = Connection::new(open());
        c.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY, v bigint)").unwrap();
        c.execute_sql("INSERT INTO t SELECT g, g FROM generate_series(1, 1000) g").unwrap();
    }
    assert_eq!(versions(&path), [5, 5]);
    for (old, version) in [(&[0, 1][..], 3), (&[0], 3), (&[1], 3), (&[0, 1], 4), (&[1], 4)] {
        old.iter().for_each(|slot| set_version(&path, *slot, version));
        let db = open();
        assert_eq!(versions(&path), [5, 5], "{old:?}");
        let sum = Connection::new(db).execute_sql("SELECT sum(v)::bigint FROM t").unwrap().rows[0][0].clone();
        assert_eq!(sum, Value::Int64(500_500));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
