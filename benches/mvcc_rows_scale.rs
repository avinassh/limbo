//! End-to-end MVCC benchmark on tables large enough that the MvStore maps do not
//! fit in the CPU caches. It measures the paths that use `MvStore::rows` the most:
//! inserts, point reads by rowid, scans, short range scans and updates while all
//! rows are in the MvStore, reads through the dual cursor after a checkpoint, and
//! readers and writers on several threads.
//!
//! Run:  cargo bench -p turso_benches --bench mvcc_rows_scale [-- ROWS]

use mimalloc::MiMalloc;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;
use turso_core::{
    ConnectOpts, Connection, Database, MemoryIO, SessionRole, Statement, StepResult, Value,
};
use turso_sqlite::SqliteDialect;

#[global_allocator]
static ALLOC: MiMalloc = MiMalloc;

const THREADS: usize = 4;

fn main() {
    let rows: i64 = std::env::args()
        .skip(1)
        .find_map(|a| a.parse().ok())
        .unwrap_or(200_000);
    let io = Arc::new(MemoryIO::new());
    let db = Database::open_file(io, "rows-scale.db", Arc::new(SqliteDialect)).unwrap();
    let conn = connect(&db);
    execute(&db, &conn, "PRAGMA journal_mode = 'mvcc'");
    execute(&db, &conn, "PRAGMA mvcc_checkpoint_threshold = -1");
    execute(&db, &conn, "PRAGMA cache_size = -1048576");
    execute(
        &db,
        &conn,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, p TEXT)",
    );
    println!("rows: {rows}");
    let mut results: Vec<(&str, f64, &str)> = Vec::new();
    let mut report = |name: &'static str, ns: f64, unit: &'static str| {
        println!("{name:>36} {ns:>10.1} ns/{unit}");
        results.push((name, ns, unit));
    };

    // --- All rows in the MvStore -------------------------------------------------
    let t = Instant::now();
    let mut insert = conn
        .prepare("INSERT INTO t VALUES (?1, ?1, 'payload-payload-payload')")
        .unwrap();
    for chunk in (1..=rows).collect::<Vec<_>>().chunks(1000) {
        execute(&db, &conn, "BEGIN");
        for &id in chunk {
            run(&db, &mut insert, &[Value::from_i64(id)]);
        }
        execute(&db, &conn, "COMMIT");
    }
    report("mvstore/insert_seq", per(t, rows as usize), "row");

    let queries = 200_000usize;
    let mut point = conn.prepare("SELECT v FROM t WHERE id = ?1").unwrap();
    let t = Instant::now();
    let mut rng = Rng::new(1);
    for _ in 0..queries {
        assert_eq!(
            run(&db, &mut point, &[Value::from_i64(rng.gen_range(1..=rows))]),
            1
        );
    }
    report("mvstore/point_select", per(t, queries), "query");

    let t = Instant::now();
    let mut rng = Rng::new(2);
    for _ in 0..queries {
        // Misses: rowids between the rows of the table do not exist.
        assert_eq!(
            run(
                &db,
                &mut point,
                &[Value::from_i64(rng.gen_range(rows + 1..=rows * 2))]
            ),
            0
        );
    }
    report("mvstore/point_select_miss", per(t, queries), "query");

    let mut scan = conn.prepare("SELECT v FROM t").unwrap();
    let t = Instant::now();
    for _ in 0..5 {
        assert_eq!(run(&db, &mut scan, &[]), rows as usize);
    }
    report("mvstore/full_scan", per(t, 5 * rows as usize), "row");

    let mut scan_rev = conn.prepare("SELECT v FROM t ORDER BY id DESC").unwrap();
    let t = Instant::now();
    for _ in 0..5 {
        assert_eq!(run(&db, &mut scan_rev, &[]), rows as usize);
    }
    report("mvstore/full_scan_desc", per(t, 5 * rows as usize), "row");

    let ranges = 50_000usize;
    let mut range = conn
        .prepare("SELECT v FROM t WHERE id >= ?1 AND id < ?1 + 10")
        .unwrap();
    let t = Instant::now();
    let mut rng = Rng::new(3);
    for _ in 0..ranges {
        assert_eq!(
            run(
                &db,
                &mut range,
                &[Value::from_i64(rng.gen_range(1..=rows - 10))]
            ),
            10
        );
    }
    report("mvstore/range_10", per(t, ranges), "query");

    let updates = 100_000usize;
    let mut update = conn
        .prepare("UPDATE t SET v = v + 1 WHERE id = ?1")
        .unwrap();
    let t = Instant::now();
    let mut rng = Rng::new(4);
    for _ in 0..updates / 100 {
        execute(&db, &conn, "BEGIN");
        for _ in 0..100 {
            run(
                &db,
                &mut update,
                &[Value::from_i64(rng.gen_range(1..=rows))],
            );
        }
        execute(&db, &conn, "COMMIT");
    }
    report("mvstore/update_random", per(t, updates), "row");

    // --- Several threads, all rows in the MvStore ---------------------------------
    let t = Instant::now();
    std::thread::scope(|s| {
        for i in 0..THREADS {
            let db = &db;
            s.spawn(move || {
                let conn = connect(db);
                let mut point = conn.prepare("SELECT v FROM t WHERE id = ?1").unwrap();
                let mut rng = Rng::new(10 + i as u64);
                for _ in 0..queries / THREADS {
                    assert_eq!(
                        run(db, &mut point, &[Value::from_i64(rng.gen_range(1..=rows))]),
                        1
                    );
                }
            });
        }
    });
    report("mvstore/point_select_4t (total)", per(t, queries), "query");

    let per_thread = rows / THREADS as i64 / 2;
    let t = Instant::now();
    std::thread::scope(|s| {
        for i in 0..THREADS {
            let db = &db;
            s.spawn(move || {
                let conn = connect(db);
                let mut insert = conn
                    .prepare("INSERT INTO t VALUES (?1, ?1, 'payload-payload-payload')")
                    .unwrap();
                // Each thread writes its own range of rowids, so no two transactions conflict.
                let base = rows * 2 + i as i64 * per_thread;
                for chunk in (base..base + per_thread).collect::<Vec<_>>().chunks(100) {
                    execute(db, &conn, "BEGIN CONCURRENT");
                    for &id in chunk {
                        run(db, &mut insert, &[Value::from_i64(id)]);
                    }
                    execute(db, &conn, "COMMIT");
                }
            });
        }
    });
    report(
        "mvstore/insert_concurrent_4t (total)",
        per(t, per_thread as usize * THREADS),
        "row",
    );

    // --- After a checkpoint: rows in the B-tree, 10% of them changed since ------------
    execute(&db, &conn, "PRAGMA wal_checkpoint(TRUNCATE)");
    let mut rng = Rng::new(5);
    execute(&db, &conn, "BEGIN");
    for _ in 0..rows / 10 {
        run(
            &db,
            &mut update,
            &[Value::from_i64(rng.gen_range(1..=rows))],
        );
    }
    execute(&db, &conn, "COMMIT");
    let total = run(&db, &mut scan, &[]);

    let t = Instant::now();
    for _ in 0..5 {
        assert_eq!(run(&db, &mut scan, &[]), total);
    }
    report("dual/full_scan", per(t, 5 * total), "row");

    let t = Instant::now();
    for _ in 0..5 {
        assert_eq!(run(&db, &mut scan_rev, &[]), total);
    }
    report("dual/full_scan_desc", per(t, 5 * total), "row");

    let t = Instant::now();
    let mut rng = Rng::new(6);
    for _ in 0..queries {
        assert_eq!(
            run(&db, &mut point, &[Value::from_i64(rng.gen_range(1..=rows))]),
            1
        );
    }
    report("dual/point_select", per(t, queries), "query");

    let t = Instant::now();
    let mut rng = Rng::new(7);
    for _ in 0..ranges {
        assert_eq!(
            run(
                &db,
                &mut range,
                &[Value::from_i64(rng.gen_range(1..=rows - 10))]
            ),
            10
        );
    }
    report("dual/range_10", per(t, ranges), "query");

    println!("\n| workload | ns |\n|---|--:|");
    for (name, ns, unit) in &results {
        println!("| {name} | {ns:.1} /{unit} |");
    }
}

/// A small xorshift generator, so the benchmark needs no RNG crate.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn gen_range(&mut self, range: std::ops::RangeInclusive<i64>) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let span = (range.end() - range.start() + 1) as u64;
        range.start() + (self.0 % span) as i64
    }
}

fn per(t: Instant, n: usize) -> f64 {
    t.elapsed().as_nanos() as f64 / n as f64
}

fn connect(db: &Arc<Database>) -> Arc<Connection> {
    db.connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap()
}

fn execute(db: &Database, conn: &Arc<Connection>, sql: &str) {
    let mut stmt = conn.prepare(sql).unwrap();
    run(db, &mut stmt, &[]);
}

/// Binds `params`, steps `stmt` to the end, resets it and returns the number of rows.
fn run(db: &Database, stmt: &mut Statement, params: &[Value]) -> usize {
    for (i, p) in params.iter().enumerate() {
        stmt.bind_at((i + 1).try_into().unwrap(), p.clone())
            .unwrap();
    }
    let mut rows = 0;
    loop {
        match stmt.step().unwrap() {
            StepResult::Row => {
                black_box(stmt.row());
                rows += 1;
            }
            StepResult::IO | StepResult::Yield | StepResult::Sleep { .. } => db.io.step().unwrap(),
            StepResult::Done => break,
            StepResult::Interrupt | StepResult::Busy => panic!("unexpected step result"),
        }
    }
    stmt.reset().unwrap();
    rows
}
