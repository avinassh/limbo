//! Measures the memory of the map that holds the table rows of the MVCC store
//! (`MvStore::rows`), and the latency percentiles of single operations on it. The
//! divan benchmark `benches/mvcc_rows_benchmark.rs` measures only the mean time of
//! many operations, so it cannot show these numbers.
//!
//! Memory: a counting allocator gives the live heap and the highest live heap. Each
//! scenario uses a new database in a temporary directory, so the database file is not
//! on the heap.
//!
//!   - fill      : heap per row after the inserts of `--rows` rows, for dense,
//!     shuffled and sparse ids.
//!   - drain     : heap that stays after all rows are deleted and a checkpoint
//!     removes them.
//!   - refill    : heap per row after a second table gets `--rows` rows when the
//!     first table is empty. It shows if a table can use memory that another table
//!     freed.
//!   - queue     : a window of rows that moves: each transaction inserts rows after
//!     the last row and deletes the first rows, and checkpoints remove the deleted
//!     rows. The heap must stay flat.
//!   - table churn : tables that are created, filled and dropped. The heap must not
//!     grow with each table.
//!   - tables    : heap per row when the same rows are in 1 to 1000 tables.
//!
//! Latency: each operation is one transaction, timed alone. The report gives the
//! percentiles from p50 to the maximum. The database is in memory, so the file system
//! does not add latency.
//!
//! Run:  cargo run --release -p memory-benchmark --bin mvcc-rows-report -- --help

use anyhow::Result;
use clap::{Parser, ValueEnum};
use mimalloc::MiMalloc;
use serde::Serialize;
use std::alloc::{GlobalAlloc, Layout};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Instant;
use turso_core::{
    ConnectOpts, Connection, Database, IO, MemoryIO, PlatformIO, SessionRole, Statement,
    StepResult, Value,
};
use turso_sqlite::SqliteDialect;

#[global_allocator]
static ALLOC: Counting = Counting;

#[derive(Parser)]
#[command(about = "Measure the memory and the latency percentiles of the MVCC row map")]
struct Args {
    #[arg(long, default_value = "all")]
    mode: Mode,
    /// Rows in the table of each scenario.
    #[arg(long, default_value = "1000000")]
    rows: usize,
    /// Timed operations in each latency scenario.
    #[arg(long, default_value = "200000")]
    ops: usize,
    /// Threads in the latency scenarios that use threads.
    #[arg(long, default_value = "4")]
    threads: usize,
    /// Also writes the report to this file as JSON.
    #[arg(long)]
    json: Option<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    Memory,
    Latency,
    All,
}

/// One line of the report: a scenario and its numbers.
#[derive(Serialize)]
struct Entry {
    name: String,
    values: BTreeMap<&'static str, f64>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut report = Vec::new();
    if matches!(args.mode, Mode::Memory | Mode::All) {
        memory(&args, &mut report)?;
    }
    if matches!(args.mode, Mode::Latency | Mode::All) {
        // The counters are shared by all threads, so they would add contention to
        // the latency.
        COUNTING.store(false, Ordering::Relaxed);
        latency(&args, &mut report);
    }
    if let Some(path) = &args.json {
        std::fs::write(path, serde_json::to_string_pretty(&report)?)?;
    }
    Ok(())
}

// --- memory --------------------------------------------------------------------

fn memory(args: &Args, report: &mut Vec<Entry>) -> Result<()> {
    let dir = std::env::temp_dir().join(format!("turso-mvcc-rows-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let rows = args.rows;
    for ids in [Ids::Dense, Ids::Shuffled, Ids::Sparse] {
        let bench = Bench::open_file(&dir, &format!("fill-{}", ids.name()))?;
        let keys = ids.make(rows);
        let start = bench.settled_heap();
        reset_peak();
        bench.create_table("t");
        bench.insert_rows("t", &keys);
        let filled = bench.settled_heap();
        let per_row = |bytes: usize| bytes.saturating_sub(start) as f64 / rows as f64;
        push(
            report,
            format!("memory/fill/{}", ids.name()),
            [
                ("live_bytes_per_row", per_row(filled)),
                ("peak_bytes_per_row", per_row(peak())),
                ("rss_mib", rss_mib()),
            ],
        );

        // The rows were never in the B-tree, so the checkpoint writes nothing and its
        // garbage collection removes all of them.
        bench.execute("DELETE FROM t");
        bench.checkpoint();
        let drained = bench.settled_heap();
        push(
            report,
            format!("memory/drain/{}", ids.name()),
            [
                ("retained_bytes_per_row", per_row(drained)),
                ("retained_mib", mib(drained.saturating_sub(start))),
            ],
        );

        reset_peak();
        bench.create_table("u");
        bench.insert_rows("u", &keys);
        let refilled = bench.settled_heap();
        push(
            report,
            format!("memory/refill/{}", ids.name()),
            [
                ("live_bytes_per_row", per_row(refilled)),
                ("peak_bytes_per_row", per_row(peak())),
            ],
        );
    }
    queue(&dir, rows, report)?;
    table_churn(&dir, report)?;
    for tables in [1, 10, 100, 1000] {
        many_tables(&dir, tables, report)?;
    }
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// Rows in one transaction of the memory scenarios.
const BATCH: usize = 1000;

/// A window of `rows / 10` rows moves over `rows` ids.
fn queue(dir: &std::path::Path, rows: usize, report: &mut Vec<Entry>) -> Result<()> {
    let window = (rows / 10).max(BATCH);
    let bench = Bench::open_file(dir, "queue")?;
    bench.create_table("t");
    let first: Vec<i64> = (1..=window as i64).collect();
    bench.insert_rows("t", &first);
    bench.checkpoint();
    let start = bench.settled_heap();
    reset_peak();
    let mut insert = bench.conn.prepare(INSERT_ROW.replace("{}", "t"))?;
    let mut delete = bench.conn.prepare("DELETE FROM t WHERE id = ?1")?;
    let mut oldest = 1;
    let mut next = window as i64 + 1;
    let batches = rows / BATCH;
    for batch in 0..batches {
        bench.execute("BEGIN");
        for _ in 0..BATCH {
            bench.run(&mut insert, next);
            bench.run(&mut delete, oldest);
            next += 1;
            oldest += 1;
        }
        bench.execute("COMMIT");
        if batch % 10 == 9 {
            bench.checkpoint();
        }
    }
    bench.checkpoint();
    let end = bench.settled_heap();
    push(
        report,
        "memory/queue".to_string(),
        [
            ("window_rows", window as f64),
            ("moved_rows", (batches * BATCH) as f64),
            ("growth_mib", mib(end.saturating_sub(start))),
            ("peak_over_start_mib", mib(peak().saturating_sub(start))),
        ],
    );
    Ok(())
}

/// Creates a table, inserts 100 rows, drops it, and does this 2000 times.
fn table_churn(dir: &std::path::Path, report: &mut Vec<Entry>) -> Result<()> {
    const CYCLES: usize = 2000;
    let bench = Bench::open_file(dir, "table-churn")?;
    let ids: Vec<i64> = (1..=100).collect();
    // The first cycles allocate caches that later cycles use again.
    let mut cycle = 0;
    let mut run_cycles = |count: usize| {
        for _ in 0..count {
            let name = format!("c{cycle}");
            cycle += 1;
            bench.create_table(&name);
            bench.insert_rows(&name, &ids);
            bench.execute(&format!("DROP TABLE {name}"));
            if cycle % 100 == 0 {
                bench.checkpoint();
            }
        }
    };
    run_cycles(100);
    let start = bench.settled_heap();
    run_cycles(CYCLES);
    bench.checkpoint();
    let end = bench.settled_heap();
    push(
        report,
        "memory/table_churn".to_string(),
        [
            ("cycles", CYCLES as f64),
            (
                "growth_bytes_per_table",
                end.saturating_sub(start) as f64 / CYCLES as f64,
            ),
        ],
    );
    Ok(())
}

/// 100 000 rows in `tables` tables.
fn many_tables(dir: &std::path::Path, tables: usize, report: &mut Vec<Entry>) -> Result<()> {
    const ROWS: usize = 100_000;
    let bench = Bench::open_file(dir, &format!("tables-{tables}"))?;
    // Create the tables first, so that the heap of the schema is not in the result.
    for table in 0..tables {
        bench.create_table(&format!("t{table}"));
    }
    let start = bench.settled_heap();
    let ids: Vec<i64> = (1..=(ROWS / tables) as i64).collect();
    for table in 0..tables {
        bench.insert_rows(&format!("t{table}"), &ids);
    }
    let end = bench.settled_heap();
    push(
        report,
        format!("memory/tables/{tables}"),
        [(
            "live_bytes_per_row",
            end.saturating_sub(start) as f64 / ROWS as f64,
        )],
    );
    Ok(())
}

// --- latency -------------------------------------------------------------------

fn latency(args: &Args, report: &mut Vec<Entry>) {
    let rows = args.rows;
    let ops = args.ops;
    let threads = args.threads;

    let bench = Bench::open_memory(rows);
    let mut insert = bench.conn.prepare(INSERT_ROW.replace("{}", "t")).unwrap();
    let mut next = rows as i64;
    let samples = time_ops(ops, || {
        next += 1;
        bench.run(&mut insert, next);
    });
    push_latency(report, "latency/insert_tail", samples);

    let even: Vec<i64> = (1..=rows as i64).map(|i| 2 * i).collect();
    let bench = Bench::open_memory_with(rows, &even);
    let mut odd: Vec<i64> = (1..=ops as i64).map(|i| 2 * i - 1).collect();
    Rng::new(1).shuffle(&mut odd);
    let mut insert = bench.conn.prepare(INSERT_ROW.replace("{}", "t")).unwrap();
    let mut odd_ids = odd.into_iter();
    let samples = time_ops(ops, || {
        bench.run(&mut insert, odd_ids.next().unwrap());
    });
    push_latency(report, "latency/insert_between", samples);

    let bench = Bench::open_memory(rows);
    let mut update = bench
        .conn
        .prepare("UPDATE t SET v = v + 1 WHERE id = ?1")
        .unwrap();
    let mut rng = Rng::new(2);
    let samples = time_ops(ops, || {
        bench.run(&mut update, rng.id(rows));
    });
    push_latency(report, "latency/update", samples);

    let mut read = bench.conn.prepare("SELECT v FROM t WHERE id = ?1").unwrap();
    let mut rng = Rng::new(3);
    let samples = time_ops(ops, || {
        assert_eq!(bench.run(&mut read, rng.id(rows)), 1);
    });
    push_latency(report, "latency/read", samples);

    let label = |name: &str| format!("latency/{name}_{threads}t");
    let samples = on_threads(&bench, threads, ops, None, |conn, thread| {
        let mut read = conn.prepare("SELECT v FROM t WHERE id = ?1").unwrap();
        let mut rng = Rng::new(10 + thread as u64);
        move |db: &Database| assert_eq!(run(db, &mut read, rng.id(rows)), 1)
    });
    push_latency(report, &label("read"), samples);

    let samples = on_threads(&bench, threads, ops, None, |conn, thread| {
        let mut read = conn.prepare("SELECT v FROM t WHERE id = ?1").unwrap();
        let mut rng = Rng::new(20 + thread as u64);
        move |db: &Database| assert_eq!(run(db, &mut read, rng.id(HOT)), 1)
    });
    push_latency(report, &label("read_hot"), samples);

    let samples = on_threads(&bench, threads, ops, None, |conn, thread| {
        let mut stmts = Concurrent::new(conn, "UPDATE t SET v = v + 1 WHERE id = ?1");
        let mut rng = Rng::new(30 + thread as u64);
        let own = thread as i64 + 1;
        // Only this thread updates the ids `own + k * threads`, so no update conflicts.
        move |db: &Database| {
            let id = own + (rng.id(rows / threads) - 1) * threads as i64;
            stmts.run(db, id);
        }
    });
    push_latency(report, &label("update"), samples);

    let bench = Bench::open_memory(rows);
    let samples = on_threads(&bench, threads, ops, None, |conn, thread| {
        let mut stmts = Concurrent::new(conn, &INSERT_ROW.replace("{}", "t"));
        let mut seq = 0;
        // The threads insert after the last row, and their ids alternate.
        move |db: &Database| {
            seq += 1;
            stmts.run(db, rows as i64 + seq * threads as i64 + thread as i64);
        }
    });
    push_latency(report, &label("insert_interleaved"), samples);

    // One thread reads while the other threads insert and delete rows.
    let bench = Bench::open_memory_with(rows, &even);
    let writers = threads.saturating_sub(1).max(1);
    let samples = on_threads(&bench, 1, ops, Some(writers), |conn, _| {
        let mut read = conn.prepare("SELECT v FROM t WHERE id = ?1").unwrap();
        let mut rng = Rng::new(40);
        move |db: &Database| assert_eq!(run(db, &mut read, 2 * rng.id(rows)), 1)
    });
    push_latency(
        report,
        &format!("latency/read_with_{writers}_writers"),
        samples,
    );
}

/// Number of hot rows in `read_hot`.
const HOT: usize = 16;

/// Runs `op` `ops` times and returns the time of each call in nanoseconds.
fn time_ops(ops: usize, mut op: impl FnMut()) -> Vec<u64> {
    (0..ops)
        .map(|_| {
            let start = Instant::now();
            op();
            start.elapsed().as_nanos() as u64
        })
        .collect()
}

/// Runs `ops / threads` operations on each of `threads` threads and returns the time
/// of each operation. Thread `i` gets its operation from `make(conn, i)`. With
/// `writers`, that many more threads insert and delete rows between the even ids
/// while the timed threads run.
fn on_threads<M, O>(
    bench: &Bench,
    threads: usize,
    ops: usize,
    writers: Option<usize>,
    make: M,
) -> Vec<u64>
where
    M: Fn(&Arc<Connection>, usize) -> O + Sync,
    O: FnMut(&Database),
{
    let stop = AtomicBool::new(false);
    let start = Barrier::new(threads + writers.unwrap_or(0));
    let db = &bench.db;
    std::thread::scope(|scope| {
        for writer in 0..writers.unwrap_or(0) {
            let (stop, start) = (&stop, &start);
            scope.spawn(move || {
                let conn = connect(db);
                let mut insert = Concurrent::new(&conn, &INSERT_ROW.replace("{}", "t"));
                let mut delete = Concurrent::new(&conn, "DELETE FROM t WHERE id = ?1");
                let mut own: Vec<i64> = (0..bench.rows as i64)
                    .filter(|i| i % writers.unwrap() as i64 == writer as i64)
                    .map(|i| 2 * i + 1)
                    .collect();
                Rng::new(50 + writer as u64).shuffle(&mut own);
                start.wait();
                let mut step = 0;
                while !stop.load(Ordering::Relaxed) {
                    insert.run(db, own[step % own.len()]);
                    if step >= 64 {
                        delete.run(db, own[(step - 64) % own.len()]);
                    }
                    step += 1;
                }
            });
        }
        let timed: Vec<_> = (0..threads)
            .map(|thread| {
                let (make, start) = (&make, &start);
                scope.spawn(move || {
                    let conn = connect(db);
                    let mut op = make(&conn, thread);
                    start.wait();
                    time_ops(ops / threads, || op(db))
                })
            })
            .collect();
        let samples = timed
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect();
        stop.store(true, Ordering::Relaxed);
        samples
    })
}

fn push_latency(report: &mut Vec<Entry>, name: &str, mut samples: Vec<u64>) {
    samples.sort_unstable();
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize] as f64;
    let mean = samples.iter().sum::<u64>() as f64 / samples.len() as f64;
    push(
        report,
        name.to_string(),
        [
            ("mean_ns", mean),
            ("p50_ns", at(0.5)),
            ("p90_ns", at(0.9)),
            ("p99_ns", at(0.99)),
            ("p999_ns", at(0.999)),
            ("max_ns", at(1.0)),
        ],
    );
}

/// A statement that runs in its own `BEGIN CONCURRENT` transaction, so that several
/// threads can write at the same time.
struct Concurrent {
    conn: Arc<Connection>,
    stmt: Statement,
}

impl Concurrent {
    fn new(conn: &Arc<Connection>, sql: &str) -> Self {
        Self {
            conn: conn.clone(),
            stmt: conn.prepare(sql).unwrap(),
        }
    }

    fn run(&mut self, db: &Database, id: i64) {
        execute(db, &self.conn, "BEGIN CONCURRENT");
        run(db, &mut self.stmt, id);
        execute(db, &self.conn, "COMMIT");
    }
}

// --- helpers -------------------------------------------------------------------

fn push<const N: usize>(report: &mut Vec<Entry>, name: String, values: [(&'static str, f64); N]) {
    let line: Vec<String> = values.iter().map(|(k, v)| format!("{k}={v:.1}")).collect();
    println!("{name:<40} {}", line.join(" "));
    report.push(Entry {
        name,
        values: values.into_iter().collect(),
    });
}

const INSERT_ROW: &str = "INSERT INTO {} VALUES (?1, ?1, 'payload-payload-payload-payload')";

#[derive(Clone, Copy)]
enum Ids {
    /// 1..=n in order.
    Dense,
    /// 1..=n in random order.
    Shuffled,
    /// Random positive 63-bit ids.
    Sparse,
}

impl Ids {
    fn name(self) -> &'static str {
        match self {
            Self::Dense => "dense",
            Self::Shuffled => "shuffled",
            Self::Sparse => "sparse",
        }
    }

    fn make(self, rows: usize) -> Vec<i64> {
        let mut rng = Rng::new(rows as u64);
        match self {
            Self::Dense => (1..=rows as i64).collect(),
            Self::Shuffled => {
                let mut ids: Vec<i64> = (1..=rows as i64).collect();
                rng.shuffle(&mut ids);
                ids
            }
            Self::Sparse => {
                let mut seen = std::collections::HashSet::with_capacity(rows);
                let mut ids = Vec::with_capacity(rows);
                while ids.len() < rows {
                    let id = (rng.next() >> 1) as i64;
                    if id > 0 && seen.insert(id) {
                        ids.push(id);
                    }
                }
                ids
            }
        }
    }
}

struct Bench {
    db: Arc<Database>,
    conn: Arc<Connection>,
    /// The rows of table `t` when the database was made.
    rows: usize,
}

impl Bench {
    /// Opens a new MVCC database in a file in `dir`.
    fn open_file(dir: &std::path::Path, name: &str) -> Result<Self> {
        let io: Arc<dyn IO> = Arc::new(PlatformIO::new()?);
        let path = dir
            .join(format!("{name}.db"))
            .to_string_lossy()
            .into_owned();
        Ok(Self::open(io, &path, 0))
    }

    /// Opens a new MVCC database in memory with a table `t` of `rows` rows with the
    /// ids 1..=rows.
    fn open_memory(rows: usize) -> Self {
        let ids: Vec<i64> = (1..=rows as i64).collect();
        Self::open_memory_with(rows, &ids)
    }

    /// Opens a new MVCC database in memory with a table `t` of `rows` rows with the
    /// ids `ids`.
    fn open_memory_with(rows: usize, ids: &[i64]) -> Self {
        // A file name that is open already gives the open Database again.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = format!("latency-{}.db", NEXT.fetch_add(1, Ordering::Relaxed));
        let bench = Self::open(Arc::new(MemoryIO::new()), &path, rows);
        bench.create_table("t");
        bench.insert_rows("t", ids);
        bench
    }

    fn open(io: Arc<dyn IO>, path: &str, rows: usize) -> Self {
        let db = Database::open_file(io, path, Arc::new(SqliteDialect)).unwrap();
        let conn = connect(&db);
        let bench = Self { db, conn, rows };
        bench.execute("PRAGMA journal_mode = 'mvcc'");
        // All rows stay in the MvStore until a scenario checkpoints.
        bench.execute("PRAGMA mvcc_checkpoint_threshold = -1");
        bench
    }

    fn execute(&self, sql: &str) {
        execute(&self.db, &self.conn, sql);
    }

    fn checkpoint(&self) {
        self.execute("PRAGMA wal_checkpoint(TRUNCATE)");
    }

    fn create_table(&self, name: &str) {
        self.execute(&format!(
            "CREATE TABLE {name}(id INTEGER PRIMARY KEY, v INTEGER, p TEXT)"
        ));
    }

    fn insert_rows(&self, table: &str, ids: &[i64]) {
        let mut stmt = self.conn.prepare(INSERT_ROW.replace("{}", table)).unwrap();
        for batch in ids.chunks(BATCH) {
            self.execute("BEGIN");
            for &id in batch {
                self.run(&mut stmt, id);
            }
            self.execute("COMMIT");
        }
    }

    fn run(&self, stmt: &mut Statement, id: i64) -> usize {
        run(&self.db, stmt, id)
    }

    /// The live heap after small transactions. The skip maps of the MVCC store free
    /// removed entries only after later transactions move their epoch forward, so
    /// without these transactions the heap still has entries that were removed.
    fn settled_heap(&self) -> usize {
        for _ in 0..1000 {
            self.execute("SELECT count(*) FROM sqlite_schema");
        }
        CURRENT.load(Ordering::Relaxed)
    }
}

fn connect(db: &Arc<Database>) -> Arc<Connection> {
    db.connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap()
}

fn execute(db: &Database, conn: &Arc<Connection>, sql: &str) {
    let mut stmt = conn.prepare(sql).unwrap();
    drain(db, &mut stmt);
}

/// Runs `stmt` with `id` as `?1`, and returns the number of rows.
fn run(db: &Database, stmt: &mut Statement, id: i64) -> usize {
    stmt.bind_at(1.try_into().unwrap(), Value::from_i64(id))
        .unwrap();
    drain(db, stmt)
}

fn drain(db: &Database, stmt: &mut Statement) -> usize {
    let mut rows = 0;
    loop {
        match stmt.step().unwrap() {
            StepResult::Row => rows += 1,
            StepResult::IO | StepResult::Yield | StepResult::Sleep { .. } => db.io.step().unwrap(),
            StepResult::Done => break,
            StepResult::Interrupt | StepResult::Busy => unreachable!(),
        }
    }
    stmt.reset().unwrap();
    rows
}

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A number in 1..=n.
    fn id(&mut self, n: usize) -> i64 {
        (self.next() % n as u64) as i64 + 1
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, (self.next() % (i as u64 + 1)) as usize);
        }
    }
}

fn mib(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn rss_mib() -> f64 {
    memory_stats::memory_stats().map_or(0.0, |stats| mib(stats.physical_mem))
}

/// Live heap bytes, and the highest value since the last [`reset_peak`].
static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
/// False in the latency scenarios, where the counters would add contention.
static COUNTING: AtomicBool = AtomicBool::new(true);

fn reset_peak() {
    PEAK.store(CURRENT.load(Ordering::Relaxed), Ordering::Relaxed);
}

fn peak() -> usize {
    PEAK.load(Ordering::Relaxed)
}

/// mimalloc, like the benchmarks and the CLI, with counters of the live heap.
struct Counting;

impl Counting {
    fn grow(bytes: usize) {
        if COUNTING.load(Ordering::Relaxed) {
            let now = CURRENT.fetch_add(bytes, Ordering::Relaxed) + bytes;
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
    }

    fn shrink(bytes: usize) {
        if COUNTING.load(Ordering::Relaxed) {
            CURRENT.fetch_sub(bytes, Ordering::Relaxed);
        }
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { MiMalloc.alloc(layout) };
        if !ptr.is_null() {
            Self::grow(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { MiMalloc.alloc_zeroed(layout) };
        if !ptr.is_null() {
            Self::grow(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { MiMalloc.dealloc(ptr, layout) };
        Self::shrink(layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { MiMalloc.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            Self::shrink(layout.size());
            Self::grow(new_size);
        }
        new
    }
}
