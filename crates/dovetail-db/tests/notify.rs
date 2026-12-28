//! `LISTEN` and `NOTIFY` for programs that embed the database.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use dovetail_db::{Connection, Database, DatabaseOptions};

#[test]
fn connections_of_a_program_tell_each_other() {
    let dir = std::env::temp_dir().join(format!("dovetail_notify_db_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("x.db"), DatabaseOptions::default()).unwrap());
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    let woken = Arc::new(AtomicUsize::new(0));
    let count = woken.clone();
    a.on_notification(Arc::new(move || drop(count.fetch_add(1, Ordering::SeqCst))));
    a.execute_sql("LISTEN news").unwrap();
    assert!(a.is_listening() && !b.is_listening());

    b.execute_sql("NOTIFY news, 'one'").unwrap();
    // Without a connection of its own, too.
    db.execute_sql("SELECT pg_notify('news', 'two')").unwrap();
    assert_eq!(woken.load(Ordering::SeqCst), 1, "only for the first one");
    let got = a.take_notifications();
    assert_eq!(got.iter().map(|n| (&n.channel[..], &n.payload[..])).collect::<Vec<_>>(), [("news", "one"), ("news", "two")]);
    assert_eq!(got[0].sender, b.id());
    assert!(a.take_notifications().is_empty());

    // The functions for transactions do the same as the statements.
    b.begin().unwrap();
    b.execute_sql("NOTIFY news, 'kept'").unwrap();
    b.savepoint("s").unwrap();
    b.execute_sql("NOTIFY news, 'undone'").unwrap();
    b.rollback_to_savepoint("s").unwrap();
    assert!(b.execute_sql("SELECT pg_notify('news', i::text), 1 / (i - 3) FROM generate_series(1, 3) i").is_err());
    assert!(a.take_notifications().is_empty());
    b.commit().unwrap();
    assert_eq!(a.take_notifications().iter().map(|n| &n.payload[..]).collect::<Vec<_>>(), ["kept"]);

    // Nobody would ever read them there.
    assert!(db.execute_sql("LISTEN news").is_err());
    // A row that streams must not lose or repeat a message.
    let mut rows = b.open_cursor("SELECT pg_notify('news', i::text) FROM generate_series(1, 5000) i", &[]).unwrap();
    while rows.next_row().unwrap().is_some() {}
    assert_eq!(a.take_notifications().len(), 5000);

    b.execute_sql("NOTIFY news").unwrap();
    a.execute_sql("UNLISTEN *").unwrap();
    assert!(a.take_notifications().is_empty() && !a.is_listening());
    drop((a, b, rows, db));
    let _ = std::fs::remove_dir_all(&dir);
}
