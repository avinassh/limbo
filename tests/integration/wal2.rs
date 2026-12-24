//! Tests of the wal2 journal mode.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::types::Value;
use turso_core::{CheckpointMode, Connection, DatabaseOpts, LimboError};

use turso_core::{ConnectOpts, Database, OpenOptions, SessionRole};
use turso_sqlite::SqliteDialect;

use crate::common::{limbo_exec_rows, TempDatabase};
use crate::unreliable_io::UnreliableIo;

/// A blob that needs more than 1000 pages of 4096 bytes, so one transaction
/// fills the current log file and the next writer switches to the other file.
const FULL_LOG_BLOB: usize = 4_400_000;

#[test]
fn test_wal2_mode_persists_across_reopen() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y TEXT)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES (1, 'a'), (2, 'b')")
        .unwrap();
    assert_eq!(journal_mode(&conn), "wal2");
    conn.close().unwrap();
    // The last connection drains both log files when it closes.
    assert_eq!(file_len(&wal_path(&db.path)), 0);
    assert_eq!(file_len(&wal2_path(&db.path)), 0);

    let reopened = TempDatabase::new_with_existent(&db.path);
    let conn = reopened.connect_limbo();
    assert_eq!(journal_mode(&conn), "wal2");
    assert_eq!(
        limbo_exec_rows(&conn, "SELECT x, y FROM t ORDER BY x"),
        vec![
            vec![Value::Integer(1), Value::Text("a".into())],
            vec![Value::Integer(2), Value::Text("b".into())],
        ]
    );
    integrity_ok(&conn);
}

#[test]
fn test_wal2_writer_switches_log_files() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("PRAGMA wal_autocheckpoint=0").unwrap();
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    conn.execute(format!(
        "INSERT INTO t VALUES (1, randomblob({FULL_LOG_BLOB}))"
    ))
    .unwrap();
    assert_eq!(file_len(&wal2_path(&db.path)), 0);
    let wal_len = file_len(&wal_path(&db.path));
    assert!(wal_len > 1000 * 4096);

    // The first log holds more than 1000 frames, so this writer switches.
    conn.execute("INSERT INTO t VALUES (2, randomblob(1000))")
        .unwrap();
    assert!(file_len(&wal2_path(&db.path)) > 0);
    assert_eq!(file_len(&wal_path(&db.path)), wal_len);
    assert_eq!(
        rows_of(&conn),
        vec![
            vec![Value::Integer(1), Value::Integer(FULL_LOG_BLOB as i64)],
            vec![Value::Integer(2), Value::Integer(1000)],
        ]
    );
    integrity_ok(&conn);
}

#[test]
fn test_wal2_recovers_both_log_files_after_crash() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("PRAGMA wal_autocheckpoint=0").unwrap();
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    conn.execute(format!(
        "INSERT INTO t VALUES (1, randomblob({FULL_LOG_BLOB}))"
    ))
    .unwrap();
    conn.execute("INSERT INTO t VALUES (2, randomblob(1000))")
        .unwrap();
    conn.execute("UPDATE t SET y = randomblob(10) WHERE x = 1")
        .unwrap();
    assert!(file_len(&wal2_path(&db.path)) > 0);
    let expected = rows_of(&conn);

    let crashed = copy_as_crash(&db);
    let conn = crashed.connect_limbo();
    assert_eq!(journal_mode(&conn), "wal2");
    assert_eq!(rows_of(&conn), expected);
    integrity_ok(&conn);

    // The recovered state takes new commits, which survive another crash.
    conn.execute("INSERT INTO t VALUES (3, randomblob(7))")
        .unwrap();
    let expected = rows_of(&conn);
    let crashed_again = copy_as_crash(&crashed);
    let conn = crashed_again.connect_limbo();
    assert_eq!(rows_of(&conn), expected);
    integrity_ok(&conn);
}

#[test]
fn test_wal2_auto_checkpoint_copies_other_log_and_switches_back() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    conn.execute(format!(
        "INSERT INTO t VALUES (1, randomblob({FULL_LOG_BLOB}))"
    ))
    .unwrap();
    let db_len_before = file_len(&db.path);
    // This commit goes to `-wal2`. Then `-wal` holds more frames than the
    // auto-checkpoint threshold and is not current, so the commit checkpoints it.
    conn.execute("INSERT INTO t VALUES (2, randomblob(1000))")
        .unwrap();
    assert!(file_len(&db.path) > db_len_before + 1000 * 4096);

    // Fill `-wal2`. The next writer switches back to `-wal`, which was
    // checkpointed, and its new generation overwrites the old frames.
    conn.execute(format!(
        "INSERT INTO t VALUES (3, randomblob({FULL_LOG_BLOB}))"
    ))
    .unwrap();
    conn.execute("INSERT INTO t VALUES (4, randomblob(1000))")
        .unwrap();
    let expected = rows_of(&conn);
    assert_eq!(expected.len(), 4);
    integrity_ok(&conn);

    let crashed = copy_as_crash(&db);
    let conn = crashed.connect_limbo();
    assert_eq!(rows_of(&conn), expected);
    integrity_ok(&conn);
}

#[test]
fn test_wal2_reader_keeps_snapshot_across_switch_and_checkpoint() {
    let db = wal2_db();
    let writer = db.connect_limbo();
    enable_wal2(&writer);
    writer
        .execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    writer
        .execute(format!(
            "INSERT INTO t VALUES (1, randomblob({FULL_LOG_BLOB}))"
        ))
        .unwrap();

    let reader = db.connect_limbo();
    reader.execute("BEGIN").unwrap();
    assert_eq!(
        query_one(&reader, "SELECT count(*) FROM t"),
        Value::Integer(1)
    );

    // The writer switches to `-wal2`: the reader reads only `-wal`. The
    // auto-checkpoint of `-wal` must wait, because the reader sees a part of it.
    writer
        .execute("INSERT INTO t VALUES (2, randomblob(1000))")
        .unwrap();
    writer
        .execute("UPDATE t SET y = randomblob(5) WHERE x = 1")
        .unwrap();
    let result = writer
        .checkpoint(CheckpointMode::Passive {
            upper_bound_inclusive: None,
        })
        .unwrap();
    assert_eq!(result.wal_total_backfilled, 0);
    assert_eq!(
        rows_of(&reader),
        vec![vec![
            Value::Integer(1),
            Value::Integer(FULL_LOG_BLOB as i64)
        ]]
    );
    // A reader whose snapshot is older than the switch cannot write.
    assert!(matches!(
        reader.execute("INSERT INTO t VALUES (9, NULL)"),
        Err(LimboError::BusySnapshot)
    ));
    reader.execute("ROLLBACK").unwrap();

    let result = writer
        .checkpoint(CheckpointMode::Passive {
            upper_bound_inclusive: None,
        })
        .unwrap();
    assert!(result.wal_total_backfilled > 1000);
    assert_eq!(
        rows_of(&reader),
        vec![
            vec![Value::Integer(1), Value::Integer(5)],
            vec![Value::Integer(2), Value::Integer(1000)],
        ]
    );
    integrity_ok(&reader);
}

#[test]
fn test_wal2_truncate_checkpoint_empties_both_logs() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("PRAGMA wal_autocheckpoint=0").unwrap();
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    conn.execute(format!(
        "INSERT INTO t VALUES (1, randomblob({FULL_LOG_BLOB}))"
    ))
    .unwrap();
    conn.execute("INSERT INTO t VALUES (2, randomblob(1000))")
        .unwrap();
    let rows = limbo_exec_rows(&conn, "PRAGMA wal_checkpoint(TRUNCATE)");
    assert_eq!(rows[0][0], Value::Integer(0));
    assert_eq!(rows[0][1], rows[0][2]);
    assert_eq!(file_len(&wal_path(&db.path)), 0);
    assert_eq!(file_len(&wal2_path(&db.path)), 0);
    let expected = vec![
        vec![Value::Integer(1), Value::Integer(FULL_LOG_BLOB as i64)],
        vec![Value::Integer(2), Value::Integer(1000)],
    ];
    assert_eq!(rows_of(&conn), expected);

    // After the drain, writes start again in `-wal`.
    conn.execute("INSERT INTO t VALUES (3, randomblob(3))")
        .unwrap();
    assert!(file_len(&wal_path(&db.path)) > 0);
    assert_eq!(file_len(&wal2_path(&db.path)), 0);
    let crashed = copy_as_crash(&db);
    let conn = crashed.connect_limbo();
    assert_eq!(rows_of(&conn).len(), 3);
    integrity_ok(&conn);
}

#[test]
fn test_wal2_rollback_and_savepoints() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES (1, randomblob(10))")
        .unwrap();

    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO t VALUES (2, randomblob(20))")
        .unwrap();
    conn.execute("SAVEPOINT s").unwrap();
    conn.execute("INSERT INTO t VALUES (3, randomblob(30))")
        .unwrap();
    conn.execute("ROLLBACK TO s").unwrap();
    conn.execute("INSERT INTO t VALUES (4, randomblob(40))")
        .unwrap();
    conn.execute("COMMIT").unwrap();

    conn.execute("BEGIN").unwrap();
    conn.execute("DELETE FROM t").unwrap();
    conn.execute("ROLLBACK").unwrap();

    let expected = vec![
        vec![Value::Integer(1), Value::Integer(10)],
        vec![Value::Integer(2), Value::Integer(20)],
        vec![Value::Integer(4), Value::Integer(40)],
    ];
    assert_eq!(rows_of(&conn), expected);
    let crashed = copy_as_crash(&db);
    assert_eq!(rows_of(&crashed.connect_limbo()), expected);
}

#[test]
fn test_wal2_spilled_transaction() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("PRAGMA cache_size=20").unwrap();
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();

    // A transaction that is larger than the page cache spills pages to the log.
    conn.execute("BEGIN").unwrap();
    for i in 0..300 {
        conn.execute(format!("INSERT INTO t VALUES ({i}, randomblob(2000))"))
            .unwrap();
    }
    conn.execute("COMMIT").unwrap();

    conn.execute("BEGIN").unwrap();
    for i in 300..600 {
        conn.execute(format!("INSERT INTO t VALUES ({i}, randomblob(2000))"))
            .unwrap();
    }
    conn.execute("ROLLBACK").unwrap();

    assert_eq!(
        query_one(&conn, "SELECT count(*) FROM t"),
        Value::Integer(300)
    );
    integrity_ok(&conn);
    let crashed = copy_as_crash(&db);
    let conn = crashed.connect_limbo();
    assert_eq!(
        query_one(&conn, "SELECT count(*) FROM t"),
        Value::Integer(300)
    );
    integrity_ok(&conn);
}

#[test]
fn test_wal2_back_to_wal_mode() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    conn.execute(format!(
        "INSERT INTO t VALUES (1, randomblob({FULL_LOG_BLOB}))"
    ))
    .unwrap();
    conn.execute("INSERT INTO t VALUES (2, randomblob(1000))")
        .unwrap();

    let rows = limbo_exec_rows(&conn, "PRAGMA journal_mode=wal");
    assert_eq!(rows, vec![vec![Value::Text("wal".into())]]);
    assert_eq!(file_len(&wal2_path(&db.path)), 0);
    conn.execute("INSERT INTO t VALUES (3, randomblob(3))")
        .unwrap();
    let expected = rows_of(&conn);
    assert_eq!(expected.len(), 3);

    let crashed = copy_as_crash(&db);
    let conn = crashed.connect_limbo();
    assert_eq!(journal_mode(&conn), "wal");
    assert_eq!(rows_of(&conn), expected);
    integrity_ok(&conn);
}

#[test]
fn test_wal2_mode_change_rules() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    conn.execute("CREATE TABLE t(x)").unwrap();

    let other = db.connect_limbo();
    assert!(conn.execute("PRAGMA journal_mode=wal2").is_err());
    other.close().unwrap();

    conn.execute("BEGIN").unwrap();
    assert!(conn.execute("PRAGMA journal_mode=wal2").is_err());
    conn.execute("ROLLBACK").unwrap();

    enable_wal2(&conn);
    assert!(conn.execute("PRAGMA journal_mode=mvcc").is_err());
    assert_eq!(journal_mode(&conn), "wal2");
}

#[test]
fn test_wal2_requires_experimental_feature() {
    let db = TempDatabase::new_empty();
    let conn = db.connect_limbo();
    let err = conn.execute("PRAGMA journal_mode=wal2").unwrap_err();
    assert!(err.to_string().contains("experimental"), "{err}");
    assert_eq!(journal_mode(&conn), "wal");

    // A database that is in wal2 mode opens without the feature, and can
    // leave wal2 mode.
    let wal2 = wal2_db();
    let conn = wal2.connect_limbo();
    enable_wal2(&conn);
    conn.execute("CREATE TABLE t(x)").unwrap();
    conn.close().unwrap();
    let reopened = TempDatabase::new_with_existent(&wal2.path);
    let conn = reopened.connect_limbo();
    assert_eq!(journal_mode(&conn), "wal2");
    conn.execute("INSERT INTO t VALUES (1)").unwrap();
    let rows = limbo_exec_rows(&conn, "PRAGMA journal_mode=wal");
    assert_eq!(rows, vec![vec![Value::Text("wal".into())]]);
    assert_eq!(
        query_one(&conn, "SELECT count(*) FROM t"),
        Value::Integer(1)
    );
}

#[test]
fn test_wal2_vacuum() {
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    for i in 0..50 {
        conn.execute(format!("INSERT INTO t VALUES ({i}, randomblob(3000))"))
            .unwrap();
    }
    conn.execute("DELETE FROM t WHERE x % 2 = 0").unwrap();
    conn.execute("VACUUM").unwrap();
    assert_eq!(
        query_one(&conn, "SELECT count(*) FROM t"),
        Value::Integer(25)
    );
    integrity_ok(&conn);
    assert_eq!(file_len(&wal_path(&db.path)), 0);
    assert_eq!(file_len(&wal2_path(&db.path)), 0);
}

/// A truncate checkpoint copies both log files and then truncates them. The
/// newer file must not lose its frames while the older file keeps its frames:
/// then recovery replays the older frames over the newer pages in the
/// database file. So the checkpoint makes the truncation of the older file
/// durable before it truncates the newer file.
#[test]
fn test_wal2_truncate_checkpoint_crash_keeps_newer_pages() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("crash.db");
    let db_path = db_path.to_str().unwrap().to_string();
    let io = Arc::new(UnreliableIo::new());
    let db = Database::open(
        io.clone(),
        &db_path,
        OpenOptions::new(Arc::new(SqliteDialect)).db_opts(DatabaseOpts::new().with_wal2(true)),
    )
    .unwrap();
    let conn = db
        .connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap();
    enable_wal2(&conn);
    conn.execute("PRAGMA wal_autocheckpoint=0").unwrap();
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    conn.execute(format!(
        "INSERT INTO t VALUES (1, randomblob({FULL_LOG_BLOB}))"
    ))
    .unwrap();
    // The writer switches to `-wal2`, so `-wal` is the older file. The
    // update changes pages that `-wal` holds too.
    conn.execute("INSERT INTO t VALUES (2, randomblob(1000))")
        .unwrap();
    conn.execute("UPDATE t SET y = randomblob(10) WHERE x = 1")
        .unwrap();
    let expected = rows_of(&conn);

    io.mark_all_durable();
    let wal = format!("{db_path}-wal");
    let wal2 = format!("{db_path}-wal2");
    // The power loss comes while the truncation of the older file syncs.
    io.arm_crash_on_sync(&wal);
    let rows = limbo_exec_rows(&conn, "PRAGMA wal_checkpoint(TRUNCATE)");
    assert_eq!(rows[0][0], Value::Integer(0));
    let snapshot = io
        .take_crash_snapshot()
        .expect("the truncation of -wal syncs");

    // The truncation of `-wal` is lost. Any change to `-wal2` that is
    // not synced can reach the disk.
    let image = snapshot.image_keeping_pending_of(|_| false, &wal2);
    let (_dir, recovered) = UnreliableIo::recover_image(&image, &db_path, None).unwrap();
    assert_eq!(rows_of(&recovered), expected);
    integrity_ok(&recovered);
}

/// One writer appends to the log long enough to switch the log files many
/// times, while readers and a checkpointer run. Each reader sees a consistent
/// snapshot that is not older than its last snapshot.
#[test]
fn test_wal2_concurrent_readers_writer_and_checkpoints() {
    use std::sync::atomic::{AtomicBool, Ordering};

    const ROWS: i64 = 300;
    const BLOB: i64 = 100_000;
    let db = wal2_db();
    let conn = db.connect_limbo();
    enable_wal2(&conn);
    conn.execute("CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB)")
        .unwrap();
    let done = Arc::new(AtomicBool::new(false));

    let mut readers = Vec::new();
    for _ in 0..2 {
        let database = db.db.clone();
        let done = done.clone();
        readers.push(std::thread::spawn(move || {
            let conn = database
                .connect(ConnectOpts::new(SessionRole::Superuser))
                .unwrap();
            let mut last_max = 0;
            let mut reads = 0;
            while !done.load(Ordering::Acquire) {
                let row = match try_query_ints(
                    &conn,
                    "SELECT count(*), coalesce(sum(length(y)), 0), coalesce(max(x), 0) FROM t",
                ) {
                    Ok(row) => row,
                    Err(LimboError::Busy) => continue,
                    Err(err) => panic!("reader failed: {err}"),
                };
                let [count, sum, max] = row[..] else {
                    panic!("unexpected row {row:?}");
                };
                assert_eq!(sum, count * BLOB, "a snapshot must be consistent");
                assert!(max >= last_max, "a snapshot must not go back in time");
                last_max = max;
                reads += 1;
            }
            reads
        }));
    }
    let checkpointer = {
        let database = db.db.clone();
        let done = done.clone();
        std::thread::spawn(move || {
            let conn = database
                .connect(ConnectOpts::new(SessionRole::Superuser))
                .unwrap();
            while !done.load(Ordering::Acquire) {
                match conn.checkpoint(CheckpointMode::Passive {
                    upper_bound_inclusive: None,
                }) {
                    Ok(_) | Err(LimboError::Busy) => {}
                    Err(err) => panic!("checkpoint failed: {err}"),
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        })
    };

    for i in 1..=ROWS {
        loop {
            match conn.execute(format!("INSERT INTO t VALUES ({i}, randomblob({BLOB}))")) {
                Ok(()) => break,
                Err(LimboError::Busy) => continue,
                Err(err) => panic!("writer failed: {err}"),
            }
        }
        if i % 20 == 0 {
            conn.execute(format!("DELETE FROM t WHERE x <= {}", i - 10))
                .unwrap();
        }
    }
    done.store(true, Ordering::Release);
    for reader in readers {
        assert!(reader.join().unwrap() > 0);
    }
    checkpointer.join().unwrap();

    let expected = rows_of(&conn);
    assert_eq!(expected.len(), 10);
    integrity_ok(&conn);
    let crashed = copy_as_crash(&db);
    let conn = crashed.connect_limbo();
    assert_eq!(rows_of(&conn), expected);
    integrity_ok(&conn);
}

/// A new database that allows `PRAGMA journal_mode=wal2`.
fn wal2_db() -> TempDatabase {
    TempDatabase::builder()
        .with_opts(DatabaseOpts::new().with_wal2(true))
        .build()
}

fn wal_path(db: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wal", db.display()))
}

fn wal2_path(db: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wal2", db.display()))
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn query_one(conn: &Arc<Connection>, sql: &str) -> Value {
    let rows = limbo_exec_rows(conn, sql);
    assert_eq!(rows.len(), 1, "{sql} must return one row");
    rows[0][0].clone()
}

fn journal_mode(conn: &Arc<Connection>) -> String {
    match query_one(conn, "PRAGMA journal_mode") {
        Value::Text(mode) => mode,
        other => panic!("unexpected journal_mode value {other:?}"),
    }
}

fn enable_wal2(conn: &Arc<Connection>) {
    let rows = limbo_exec_rows(conn, "PRAGMA journal_mode=wal2");
    assert_eq!(rows, vec![vec![Value::Text("wal2".into())]]);
}

fn integrity_ok(conn: &Arc<Connection>) {
    assert_eq!(
        query_one(conn, "PRAGMA integrity_check"),
        Value::Text("ok".into())
    );
}

/// The integer columns of the one row that `sql` returns.
fn try_query_ints(conn: &Arc<Connection>, sql: &str) -> Result<Vec<i64>, LimboError> {
    let mut stmt = conn.prepare(sql)?;
    let mut values = Vec::new();
    stmt.run_with_row_callback(|row| {
        values = row
            .get_values()
            .map(|value| match value {
                turso_core::Value::Numeric(turso_core::Numeric::Integer(v)) => *v,
                other => panic!("unexpected value {other:?}"),
            })
            .collect();
        Ok(())
    })?;
    Ok(values)
}

fn rows_of(conn: &Arc<Connection>) -> Vec<Vec<Value>> {
    limbo_exec_rows(conn, "SELECT x, length(y) FROM t ORDER BY x")
}

/// Copies the database file and both log files, as a crash would leave them.
fn copy_as_crash(db: &TempDatabase) -> TempDatabase {
    let dir = tempfile::tempdir().unwrap().keep();
    let path = dir.join("crash.db");
    std::fs::copy(&db.path, &path).unwrap();
    for (from, to) in [
        (wal_path(&db.path), wal_path(&path)),
        (wal2_path(&db.path), wal2_path(&path)),
    ] {
        if from.exists() {
            std::fs::copy(from, to).unwrap();
        }
    }
    TempDatabase::new_with_existent(&path)
}
