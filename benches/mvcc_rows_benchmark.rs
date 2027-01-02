//! Benchmarks for the map that holds the table rows of the MVCC store
//! (`MvStore::rows`). Each benchmark builds its own database, so one benchmark does
//! not change what the next one measures. divan runs each benchmark many times and
//! prints the fastest, slowest, median and mean time of a call, and the number of
//! items (rows or queries) per second.
//!
//! The groups:
//!
//!   - read     : point reads (hits, misses, hot ids, Zipf ids), short ranges in both
//!     directions and full scans in both directions.
//!   - write    : inserts, inserts with automatic rowids, updates of random and of hot
//!     rows, deletes, and updates and inserts that are rolled back.
//!   - threads  : reads, updates and inserts from several threads, and reads and scans
//!     while other threads insert and delete rows.
//!   - tables   : reads, inserts and scans when the same number of rows is in 1 to
//!     1000 tables.
//!   - store    : reads, updates and inserts through the MvStore API without SQL, so
//!     that the map is a larger part of the time.
//!   - maintain : checkpoint, garbage collection, recovery of the logical log when the
//!     database opens, and tables that are created and dropped.
//!
//! Many benchmarks run for each table size and for each pattern of row ids:
//!
//!   - dense     : ids 1..=n, inserted in order.
//!   - shuffled  : even ids, inserted in random order. New rows go between rows.
//!   - sparse    : random positive 63-bit ids, inserted in random order.
//!   - negative  : ids -1, -2, ..., so that each insert goes before all other rows.
//!   - clustered : runs of 64 ids at random places, with the runs in random order.
//!
//! The names of the cases are `<ids>/<rows>`, `<threads>t/<rows>` or the number of
//! tables.
//!
//! divan measures only time. `perf/memory`'s `mvcc-rows-report` measures the memory of
//! the map and the latency percentiles of single operations.
//!
//! No benchmark checkpoints automatically (`mvcc_checkpoint_threshold = -1`), so all
//! rows stay in the MvStore, except in the benchmarks that measure a checkpoint.
//!
//! The environment variables `MVCC_ROWS_BENCH_ROWS` and `MVCC_ROWS_BENCH_THREADS`
//! replace the table sizes and the thread counts. An example:
//! `MVCC_ROWS_BENCH_ROWS=10000,100000`.
//!
//! Run:  cargo bench -p turso_benches --bench mvcc_rows_benchmark

use divan::counter::ItemsCount;
use divan::{black_box, Bencher};
use mimalloc::MiMalloc;
use std::collections::HashSet;
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::JoinHandle;
use turso_core::alloc::DynAllocator;
use turso_core::mvcc::clock::MvccClock;
use turso_core::mvcc::database::{MVTableId, MvStore, Row, RowID, RowKey};
use turso_core::types::{IOResult, ImmutableRecord, Text};
use turso_core::{
    ConnectOpts, Connection, Database, MemoryIO, SessionRole, Statement, StepResult, Value,
};
use turso_sqlite::SqliteDialect;

#[global_allocator]
static ALLOC: MiMalloc = MiMalloc;

/// Table sizes. CodSpeed runs each benchmark in a simulator, which is slow, so it
/// uses only small tables.
#[cfg(not(feature = "codspeed"))]
const DEFAULT_ROWS: &[usize] = &[1_000, 10_000, 100_000, 1_000_000];
#[cfg(feature = "codspeed")]
const DEFAULT_ROWS: &[usize] = &[10_000];

/// Thread counts. The counts above the number of cores show what a thread that
/// the OS stops while it holds a latch costs the other threads.
#[cfg(not(feature = "codspeed"))]
const DEFAULT_THREADS: &[usize] = &[1, 2, 4, 8];
#[cfg(feature = "codspeed")]
const DEFAULT_THREADS: &[usize] = &[1, 4];

/// Numbers of writer threads for the benchmarks that read while other threads write.
/// 0 gives the time without writers.
#[cfg(not(feature = "codspeed"))]
const WRITERS: &[usize] = &[0, 1, 3];
#[cfg(feature = "codspeed")]
const WRITERS: &[usize] = &[1];

#[cfg(not(feature = "codspeed"))]
const ALL_IDS: &[Ids] = &[
    Ids::Dense,
    Ids::Shuffled,
    Ids::Sparse,
    Ids::Negative,
    Ids::Clustered,
];
#[cfg(feature = "codspeed")]
const ALL_IDS: &[Ids] = &[Ids::Dense, Ids::Sparse];

/// Numbers of tables in the tables benchmarks.
#[cfg(not(feature = "codspeed"))]
const TABLES: &[usize] = &[1, 10, 100, 1000];
#[cfg(feature = "codspeed")]
const TABLES: &[usize] = &[1, 100];

/// Rows in all tables together in the tables benchmarks and in the table of the
/// threads benchmarks.
#[cfg(not(feature = "codspeed"))]
const FIXED_ROWS: usize = 100_000;
#[cfg(feature = "codspeed")]
const FIXED_ROWS: usize = 10_000;

/// Point reads in one call of a read benchmark.
const READS: usize = 1_000;

/// Rows in one transaction of an update, delete or rollback benchmark.
const SMALL_TX: usize = 100;

/// Rows in one transaction of an insert benchmark.
const LARGE_TX: usize = 1_000;

/// The benchmarks that add rows have a fixed number of calls, so that the table
/// grows by a known number of rows. The table has spare ids for more calls than
/// that, in case divan calls the function more times.
const GROWTH_CALLS: usize = 20;
const SPARE_CALLS: usize = 40;

/// Point reads of each thread in one call of a threads benchmark.
const THREAD_READS: usize = 10_000;

/// Transactions of each thread in one call of a threads benchmark that writes.
const THREAD_TXS: usize = 10;

/// Number of hot rows.
const HOT: usize = 16;

/// A table holds rows with this text, so that a row has a size like a real row.
const PAYLOAD: &str = "payload-payload-payload-payload";

/// A sample count in `main` would replace the sample counts of the benchmarks, so
/// each benchmark that needs a count sets its own.
fn main() {
    divan::main();
}

// --- read ----------------------------------------------------------------------

mod read {
    use super::*;

    #[turso_macros::divan_bench_single_call(args = keyed())]
    fn point(bencher: Bencher, case: Keyed) {
        let table = KeyedTable::new(case, 0);
        let lookups = Rng::new(1).sample(&table.ids.rows, LOOKUPS);
        bench_point(bencher, &table.bench, lookups, 1);
    }

    /// Point reads of ids that no row has. For dense and negative ids, these ids are
    /// after the last row or before the first row. For the other patterns, they are
    /// between rows.
    #[turso_macros::divan_bench_single_call(args = keyed())]
    fn point_miss(bencher: Bencher, case: Keyed) {
        let table = KeyedTable::new(case, LOOKUPS);
        let lookups = table.ids.spare.clone();
        bench_point(bencher, &table.bench, lookups, 0);
    }

    /// Point reads of the same `HOT` rows.
    #[turso_macros::divan_bench_single_call(args = rows())]
    fn point_hot(bencher: Bencher, rows: usize) {
        let table = KeyedTable::new(Keyed::dense(rows), 0);
        let mut rng = Rng::new(2);
        let hot = rng.sample(&table.ids.rows, HOT);
        let lookups = rng.sample(&hot, LOOKUPS);
        bench_point(bencher, &table.bench, lookups, 1);
    }

    /// Point reads of rows with a Zipf distribution (s = 0.99), the usual model of
    /// real access patterns.
    #[turso_macros::divan_bench_single_call(args = rows())]
    fn point_zipf(bencher: Bencher, rows: usize) {
        let table = KeyedTable::new(Keyed::dense(rows), 0);
        let lookups = zipf_sample(&table.ids.rows, LOOKUPS, &mut Rng::new(3));
        bench_point(bencher, &table.bench, lookups, 1);
    }

    /// The 10 rows from an id up.
    #[turso_macros::divan_bench_single_call(args = keyed())]
    fn range(bencher: Bencher, case: Keyed) {
        let sql = "SELECT v FROM t WHERE id >= ?1 LIMIT 10";
        bench_range(bencher, case, sql, "(rowid>=?)");
    }

    /// The 10 rows from an id down.
    #[turso_macros::divan_bench_single_call(args = keyed())]
    fn range_desc(bencher: Bencher, case: Keyed) {
        let sql = "SELECT v FROM t WHERE id <= ?1 ORDER BY id DESC LIMIT 10";
        bench_range(bencher, case, sql, "(rowid<=?)");
    }

    /// A full scan. With ids that were not inserted in order, the rows that are next
    /// to each other in the map were not allocated next to each other.
    #[turso_macros::divan_bench_single_call(args = keyed(), sample_count = 20)]
    fn scan(bencher: Bencher, case: Keyed) {
        bench_scan(bencher, case, "SELECT v FROM t");
    }

    #[turso_macros::divan_bench_single_call(args = keyed(), sample_count = 20)]
    fn scan_desc(bencher: Bencher, case: Keyed) {
        bench_scan(bencher, case, "SELECT v FROM t ORDER BY id DESC");
    }

    /// Number of ids that a read benchmark takes its lookups from. The calls take
    /// the lookups in turn, so that two calls do not read the same rows.
    const LOOKUPS: usize = 64 * READS;

    /// Reads `READS` rows from `lookups` in each call. Each read must find `found`
    /// rows.
    fn bench_point(bencher: Bencher, bench: &BenchDb, lookups: Vec<i64>, found: usize) {
        let sql = "SELECT v FROM t WHERE id = ?1";
        assert_eq!(
            bench.plan(sql),
            ["SEARCH t USING INTEGER PRIMARY KEY (rowid=?)"]
        );
        let mut stmt = bench.conn.prepare(sql).unwrap();
        let mut lookups = Cycle::new(lookups);
        bencher.counter(ItemsCount::new(READS)).bench_local(|| {
            for &id in lookups.take(READS) {
                assert_eq!(bench.query(&mut stmt, id), found);
            }
        });
    }

    fn bench_range(bencher: Bencher, case: Keyed, sql: &str, plan: &str) {
        let table = KeyedTable::new(case, 0);
        let bench = &table.bench;
        let expected = format!("SEARCH t USING INTEGER PRIMARY KEY {plan}");
        assert_eq!(bench.plan(sql), [expected], "query plan of {sql}");
        let mut stmt = bench.conn.prepare(sql).unwrap();
        let mut lookups = Cycle::new(Rng::new(4).sample(&table.ids.rows, LOOKUPS));
        bencher.counter(ItemsCount::new(READS)).bench_local(|| {
            for &id in lookups.take(READS) {
                // The range starts at a row, so it has one row at least.
                assert!(bench.query(&mut stmt, id) >= 1);
            }
        });
    }

    fn bench_scan(bencher: Bencher, case: Keyed, sql: &str) {
        let table = KeyedTable::new(case, 0);
        let bench = &table.bench;
        assert_eq!(bench.plan(sql), ["SCAN t"], "query plan of {sql}");
        let mut stmt = bench.conn.prepare(sql).unwrap();
        bencher.counter(ItemsCount::new(case.rows)).bench_local(|| {
            assert_eq!(drain(&bench.db, black_box(&mut stmt)), case.rows);
        });
    }
}

// --- write ---------------------------------------------------------------------

mod write {
    use super::*;

    /// Inserts `LARGE_TX` rows with new ids of the same pattern in each call.
    #[turso_macros::divan_bench_single_call(
        args = keyed(),
        sample_count = GROWTH_CALLS as u32,
        sample_size = 1
    )]
    fn insert(bencher: Bencher, case: Keyed) {
        let table = KeyedTable::new(case, SPARE_CALLS * LARGE_TX);
        let bench = &table.bench;
        let mut batches = table.ids.spare.chunks(LARGE_TX);
        let mut stmt = bench.conn.prepare(INSERT_ROW).unwrap();
        bencher.counter(ItemsCount::new(LARGE_TX)).bench_local(|| {
            let ids = batches.next().expect("the benchmark ran out of spare ids");
            bench.transaction("BEGIN", || {
                for &id in ids {
                    bench.query(&mut stmt, id);
                }
            });
        });
    }

    /// Inserts `LARGE_TX` rows with automatic rowids in each call.
    #[turso_macros::divan_bench_single_call(
        args = rows(),
        sample_count = GROWTH_CALLS as u32,
        sample_size = 1
    )]
    fn insert_auto(bencher: Bencher, rows: usize) {
        let table = KeyedTable::new(Keyed::dense(rows), 0);
        let bench = &table.bench;
        let sql = format!("INSERT INTO t(v, p) VALUES (1, '{PAYLOAD}')");
        let mut stmt = bench.conn.prepare(sql).unwrap();
        bencher.counter(ItemsCount::new(LARGE_TX)).bench_local(|| {
            bench.transaction("BEGIN", || {
                for _ in 0..LARGE_TX {
                    drain(&bench.db, &mut stmt);
                }
            });
        });
    }

    /// Updates `SMALL_TX` random rows in each call.
    #[turso_macros::divan_bench_single_call(args = keyed())]
    fn update(bencher: Bencher, case: Keyed) {
        let table = KeyedTable::new(case, 0);
        let lookups = Rng::new(5).sample(&table.ids.rows, 64 * SMALL_TX);
        bench_updates(bencher, &table.bench, lookups, "COMMIT");
    }

    /// Updates `SMALL_TX` rows in each call, all of them from the same `HOT` rows.
    /// Each hot row gets a long version chain until garbage collection trims it.
    #[turso_macros::divan_bench_single_call(args = rows())]
    fn update_hot(bencher: Bencher, rows: usize) {
        let table = KeyedTable::new(Keyed::dense(rows), 0);
        let mut rng = Rng::new(6);
        let hot = rng.sample(&table.ids.rows, HOT);
        let lookups = rng.sample(&hot, 64 * SMALL_TX);
        bench_updates(bencher, &table.bench, lookups, "COMMIT");
    }

    /// Updates `SMALL_TX` random rows in each call, and rolls the transaction back.
    #[turso_macros::divan_bench_single_call(args = rows())]
    fn rollback_update(bencher: Bencher, rows: usize) {
        let table = KeyedTable::new(Keyed::dense(rows), 0);
        let lookups = Rng::new(7).sample(&table.ids.rows, 64 * SMALL_TX);
        bench_updates(bencher, &table.bench, lookups, "ROLLBACK");
    }

    /// Inserts `SMALL_TX` rows between the rows in each call, and rolls the
    /// transaction back. The rollback removes the new entries of the map.
    #[turso_macros::divan_bench_single_call(args = rows())]
    fn rollback_insert(bencher: Bencher, rows: usize) {
        let table = KeyedTable::new(Keyed::new(rows, Ids::Shuffled), SMALL_TX);
        let bench = &table.bench;
        let mut stmt = bench.conn.prepare(INSERT_ROW).unwrap();
        bencher.counter(ItemsCount::new(SMALL_TX)).bench_local(|| {
            bench.execute("BEGIN");
            for &id in &table.ids.spare {
                bench.query(&mut stmt, id);
            }
            bench.execute("ROLLBACK");
        });
    }

    /// Deletes rows in random order, in transactions of `SMALL_TX` rows or fewer.
    /// The deleted rows stay in the map until garbage collection removes them.
    #[turso_macros::divan_bench_single_call(
        args = keyed(),
        sample_count = GROWTH_CALLS as u32,
        sample_size = 1
    )]
    fn delete(bencher: Bencher, case: Keyed) {
        let table = KeyedTable::new(case, 0);
        let bench = &table.bench;
        let batch = (case.rows / SPARE_CALLS).min(SMALL_TX);
        let mut doomed = table.ids.rows.clone();
        Rng::new(8).shuffle(&mut doomed);
        let mut batches = doomed.chunks(batch);
        let mut stmt = bench.conn.prepare("DELETE FROM t WHERE id = ?1").unwrap();
        bencher.counter(ItemsCount::new(batch)).bench_local(|| {
            let ids = batches.next().expect("the benchmark ran out of rows");
            bench.transaction("BEGIN", || {
                for &id in ids {
                    bench.query(&mut stmt, id);
                }
            });
        });
    }

    const INSERT_ROW: &str = "INSERT INTO t VALUES (?1, ?1, 'payload-payload-payload-payload')";

    /// Updates `SMALL_TX` rows from `lookups` in each call, and ends the transaction
    /// with `end`.
    fn bench_updates(bencher: Bencher, bench: &BenchDb, lookups: Vec<i64>, end: &str) {
        let mut stmt = bench
            .conn
            .prepare("UPDATE t SET v = v + 1 WHERE id = ?1")
            .unwrap();
        let mut lookups = Cycle::new(lookups);
        bencher.counter(ItemsCount::new(SMALL_TX)).bench_local(|| {
            bench.execute("BEGIN");
            for &id in lookups.take(SMALL_TX) {
                bench.query(&mut stmt, id);
            }
            bench.execute(end);
        });
    }
}

// --- threads -------------------------------------------------------------------

mod threads {
    use super::*;

    /// Each thread reads `THREAD_READS` random rows in each call.
    #[turso_macros::divan_bench_single_call(args = threaded())]
    fn read_uniform(bencher: Bencher, case: Threaded) {
        bench_reads(bencher, case, |ids, rng| rng.sample(ids, THREAD_READS));
    }

    /// All threads read the same `HOT` rows.
    #[turso_macros::divan_bench_single_call(args = threaded())]
    fn read_hot(bencher: Bencher, case: Threaded) {
        let hot = Rng::new(9).sample(&dense_ids(case.rows), HOT);
        bench_reads(bencher, case, move |_, rng| rng.sample(&hot, THREAD_READS));
    }

    #[turso_macros::divan_bench_single_call(args = threaded())]
    fn read_zipf(bencher: Bencher, case: Threaded) {
        let lookups = zipf_sample(&dense_ids(case.rows), 8 * THREAD_READS, &mut Rng::new(10));
        bench_reads(bencher, case, move |_, rng| {
            rng.sample(&lookups, THREAD_READS)
        });
    }

    /// Each thread updates random rows that no other thread updates, in
    /// `BEGIN CONCURRENT` transactions of `SMALL_TX` rows.
    #[turso_macros::divan_bench_single_call(args = threaded())]
    fn update_uniform(bencher: Bencher, case: Threaded) {
        let threads = case.threads as i64;
        bench_updates(bencher, case, move |thread, rng| {
            let own: Vec<i64> = (1..=case.rows as i64)
                .filter(|id| id % threads == thread as i64)
                .collect();
            rng.sample(&own, 64 * SMALL_TX)
        });
    }

    /// Each thread updates its own `HOT` rows, and the hot rows of all threads are
    /// next to each other. So the threads do not conflict, but they change the same
    /// part of the map.
    #[turso_macros::divan_bench_single_call(args = threaded())]
    fn update_hot(bencher: Bencher, case: Threaded) {
        bench_updates(bencher, case, |thread, rng| {
            let first = (thread * HOT) as i64 + 1;
            let hot: Vec<i64> = (first..first + HOT as i64).collect();
            rng.sample(&hot, 64 * SMALL_TX)
        });
    }

    /// Each thread inserts rows after the last row, in its own range of ids.
    #[turso_macros::divan_bench_single_call(
        args = threaded(),
        sample_count = GROWTH_CALLS as u32,
        sample_size = 1
    )]
    fn insert_disjoint(bencher: Bencher, case: Threaded) {
        bench_inserts(bencher, case, move |thread, seq| {
            case.rows as i64 + 1 + ((thread as i64) << 32) + seq
        });
    }

    /// The threads insert rows after the last row, and their ids alternate. So all
    /// threads insert into the same part of the map.
    #[turso_macros::divan_bench_single_call(
        args = threaded(),
        sample_count = GROWTH_CALLS as u32,
        sample_size = 1
    )]
    fn insert_interleaved(bencher: Bencher, case: Threaded) {
        let threads = case.threads as i64;
        bench_inserts(bencher, case, move |thread, seq| {
            case.rows as i64 + 1 + seq * threads + thread as i64
        });
    }

    /// Point reads on one thread while `case.threads` other threads insert and delete
    /// rows between the rows of the table.
    #[turso_macros::divan_bench_single_call(args = with_writers())]
    fn read_with_writers(bencher: Bencher, case: Threaded) {
        let (bench, _writers) = table_with_writers(case);
        let rows = even_ids(case.rows);
        let mut lookups = Cycle::new(Rng::new(11).sample(&rows, 64 * READS));
        let mut stmt = bench.conn.prepare("SELECT v FROM t WHERE id = ?1").unwrap();
        bencher.counter(ItemsCount::new(READS)).bench_local(|| {
            for &id in lookups.take(READS) {
                assert_eq!(bench.query(&mut stmt, id), 1);
            }
        });
    }

    /// A full scan on one thread while `case.threads` other threads insert and delete
    /// rows between the rows of the table.
    #[turso_macros::divan_bench_single_call(args = with_writers())]
    fn scan_with_writers(bencher: Bencher, case: Threaded) {
        let (bench, _writers) = table_with_writers(case);
        let mut stmt = bench.conn.prepare("SELECT v FROM t").unwrap();
        bencher.counter(ItemsCount::new(case.rows)).bench_local(|| {
            // The scan sees the rows of the writers that were live when it began.
            assert!(drain(&bench.db, black_box(&mut stmt)) >= case.rows);
        });
    }

    /// Each of `case.threads` threads reads the rows of `lookups(ids, rng)` in each
    /// call.
    fn bench_reads(
        bencher: Bencher,
        case: Threaded,
        lookups: impl Fn(&[i64], &mut Rng) -> Vec<i64> + Send + Sync + 'static,
    ) {
        let table = KeyedTable::new(Keyed::dense(case.rows), 0);
        let db = table.bench.db.clone();
        let ids = Arc::new(table.ids.rows);
        let workers = Workers::spawn(case.threads, move |thread| {
            let db = db.clone();
            let conn = connect(&db);
            let mut stmt = conn.prepare("SELECT v FROM t WHERE id = ?1").unwrap();
            let lookups = lookups(&ids[..], &mut Rng::new(100 + thread as u64));
            move || {
                for &id in &lookups {
                    assert_eq!(query(&db, &mut stmt, id), 1);
                }
            }
        });
        bencher
            .counter(ItemsCount::new(THREAD_READS * case.threads))
            .bench_local(|| workers.run());
    }

    /// Each of `case.threads` threads runs `THREAD_TXS` transactions of `SMALL_TX`
    /// updates of rows from `lookups(thread, rng)` in each call.
    fn bench_updates(
        bencher: Bencher,
        case: Threaded,
        lookups: impl Fn(usize, &mut Rng) -> Vec<i64> + Send + Sync + 'static,
    ) {
        let table = KeyedTable::new(Keyed::dense(case.rows), 0);
        let db = table.bench.db;
        let workers = Workers::spawn(case.threads, move |thread| {
            let db = db.clone();
            let conn = connect(&db);
            let mut stmt = conn
                .prepare("UPDATE t SET v = v + 1 WHERE id = ?1")
                .unwrap();
            let mut lookups = Cycle::new(lookups(thread, &mut Rng::new(200 + thread as u64)));
            move || {
                for _ in 0..THREAD_TXS {
                    execute(&db, &conn, "BEGIN CONCURRENT");
                    for &id in lookups.take(SMALL_TX) {
                        query(&db, &mut stmt, id);
                    }
                    execute(&db, &conn, "COMMIT");
                }
            }
        });
        bencher
            .counter(ItemsCount::new(THREAD_TXS * SMALL_TX * case.threads))
            .bench_local(|| workers.run());
    }

    /// Each of `case.threads` threads runs `THREAD_TXS` transactions of `SMALL_TX`
    /// inserts in each call. The id of the `seq`th insert of a thread is
    /// `id(thread, seq)`.
    fn bench_inserts(
        bencher: Bencher,
        case: Threaded,
        id: impl Fn(usize, i64) -> i64 + Send + Sync + 'static,
    ) {
        let table = KeyedTable::new(Keyed::dense(case.rows), 0);
        let db = table.bench.db;
        let id = Arc::new(id);
        let workers = Workers::spawn(case.threads, move |thread| {
            let db = db.clone();
            let id = id.clone();
            let conn = connect(&db);
            let mut stmt = conn.prepare(INSERT_ROW).unwrap();
            let mut seq = 0;
            move || {
                for _ in 0..THREAD_TXS {
                    execute(&db, &conn, "BEGIN CONCURRENT");
                    for _ in 0..SMALL_TX {
                        query(&db, &mut stmt, id(thread, seq));
                        seq += 1;
                    }
                    execute(&db, &conn, "COMMIT");
                }
            }
        });
        bencher
            .counter(ItemsCount::new(THREAD_TXS * SMALL_TX * case.threads))
            .bench_local(|| workers.run());
    }

    const INSERT_ROW: &str = "INSERT INTO t VALUES (?1, ?1, 'payload-payload-payload-payload')";

    /// Live rows of each writer of [`table_with_writers`].
    const WRITER_WINDOW: usize = 64;

    /// Returns a table with the even ids from 2 to `2 * case.rows`, and `case.threads`
    /// writer threads. In each transaction, a writer inserts a row with an odd id and
    /// deletes the row that it inserted `WRITER_WINDOW` transactions before. Each
    /// writer has its own odd ids, in random order, so the writers change rows in all
    /// parts of the table and never conflict.
    fn table_with_writers(case: Threaded) -> (BenchDb, Background) {
        let bench = BenchDb::new();
        bench.create_table("t");
        bench.insert_rows("t", &even_ids(case.rows));
        let db = bench.db.clone();
        let writers = case.threads;
        let rows = case.rows as i64;
        let background = Background::spawn(writers, move |writer| {
            let db = db.clone();
            let conn = connect(&db);
            let mut insert = conn.prepare(INSERT_ROW).unwrap();
            let mut delete = conn.prepare("DELETE FROM t WHERE id = ?1").unwrap();
            let mut own: Vec<i64> = (0..rows)
                .filter(|i| i % writers as i64 == writer as i64)
                .map(|i| 2 * i + 1)
                .collect();
            Rng::new(300 + writer as u64).shuffle(&mut own);
            assert!(own.len() > WRITER_WINDOW);
            let mut step = 0;
            move || {
                execute(&db, &conn, "BEGIN CONCURRENT");
                query(&db, &mut insert, own[step % own.len()]);
                if step >= WRITER_WINDOW {
                    query(&db, &mut delete, own[(step - WRITER_WINDOW) % own.len()]);
                }
                execute(&db, &conn, "COMMIT");
                step += 1;
            }
        });
        (bench, background)
    }
}

// --- tables --------------------------------------------------------------------

mod tables {
    use super::*;

    /// Reads `READS` random rows of random tables in each call.
    #[turso_macros::divan_bench_single_call(args = tables())]
    fn point(bencher: Bencher, tables: usize) {
        let db = ManyTables::new(tables);
        let mut stmts = db.prepare_all("SELECT v FROM {} WHERE id = ?1");
        let mut rng = Rng::new(12);
        let lookups: Vec<(usize, i64)> = (0..64 * READS)
            .map(|_| (rng.below(tables), 1 + rng.below(db.rows_per_table) as i64))
            .collect();
        let mut next = 0;
        bencher.counter(ItemsCount::new(READS)).bench_local(|| {
            for _ in 0..READS {
                let (table, id) = lookups[next % lookups.len()];
                next += 1;
                assert_eq!(db.bench.query(&mut stmts[table], id), 1);
            }
        });
    }

    /// Inserts `LARGE_TX` rows in each call, one into each table in turn.
    #[turso_macros::divan_bench_single_call(
        args = tables(),
        sample_count = GROWTH_CALLS as u32,
        sample_size = 1
    )]
    fn insert(bencher: Bencher, tables: usize) {
        let db = ManyTables::new(tables);
        let mut stmts =
            db.prepare_all("INSERT INTO {} VALUES (?1, ?1, 'payload-payload-payload-payload')");
        let mut next = vec![db.rows_per_table as i64 + 1; tables];
        let mut table = 0;
        bencher.counter(ItemsCount::new(LARGE_TX)).bench_local(|| {
            db.bench.transaction("BEGIN", || {
                for _ in 0..LARGE_TX {
                    db.bench.query(&mut stmts[table], next[table]);
                    next[table] += 1;
                    table = (table + 1) % tables;
                }
            });
        });
    }

    /// Scans all tables in each call.
    #[turso_macros::divan_bench_single_call(args = tables())]
    fn scan(bencher: Bencher, tables: usize) {
        let db = ManyTables::new(tables);
        let mut stmts = db.prepare_all("SELECT v FROM {}");
        bencher
            .counter(ItemsCount::new(db.rows_per_table * tables))
            .bench_local(|| {
                for stmt in &mut stmts {
                    assert_eq!(drain(&db.bench.db, black_box(stmt)), db.rows_per_table);
                }
            });
    }
}

// --- store ---------------------------------------------------------------------

/// These benchmarks call the MvStore directly. They have no SQL parser, no VDBE and no
/// cursors, so a change of the map is a larger part of their time.
mod store {
    use super::*;

    /// Reads `READS` random rows in one transaction in each call.
    #[turso_macros::divan_bench_single_call(args = rows())]
    fn read(bencher: Bencher, rows: usize) {
        let store = Store::new(Keyed::dense(rows), 0);
        let lookups = Rng::new(13).sample(&store.table.ids.rows, 64 * READS);
        bench_reads(bencher, &store, lookups);
    }

    /// Reads `READS` rows in one transaction in each call, all from the same `HOT`
    /// rows.
    #[turso_macros::divan_bench_single_call(args = rows())]
    fn read_hot(bencher: Bencher, rows: usize) {
        let store = Store::new(Keyed::dense(rows), 0);
        let mut rng = Rng::new(14);
        let hot = rng.sample(&store.table.ids.rows, HOT);
        let lookups = rng.sample(&hot, 64 * READS);
        bench_reads(bencher, &store, lookups);
    }

    /// Updates `SMALL_TX` random rows in one transaction in each call.
    #[turso_macros::divan_bench_single_call(args = rows())]
    fn update(bencher: Bencher, rows: usize) {
        let store = Store::new(Keyed::dense(rows), 0);
        let mut lookups = Cycle::new(Rng::new(15).sample(&store.table.ids.rows, 64 * SMALL_TX));
        bencher.counter(ItemsCount::new(SMALL_TX)).bench_local(|| {
            let tx = store.begin();
            for &id in lookups.take(SMALL_TX) {
                assert!(store.mv.update(tx, store.row(id)).unwrap());
            }
            store.commit(tx);
        });
    }

    /// Inserts `LARGE_TX` rows with new ids of the same pattern in one transaction in
    /// each call.
    #[turso_macros::divan_bench_single_call(
        args = keyed(),
        sample_count = GROWTH_CALLS as u32,
        sample_size = 1
    )]
    fn insert(bencher: Bencher, case: Keyed) {
        let store = Store::new(case, SPARE_CALLS * LARGE_TX);
        let mut batches = store.table.ids.spare.chunks(LARGE_TX);
        bencher.counter(ItemsCount::new(LARGE_TX)).bench_local(|| {
            let ids = batches.next().expect("the benchmark ran out of spare ids");
            let tx = store.begin();
            for &id in ids {
                store.mv.insert(tx, store.row(id)).unwrap();
            }
            store.commit(tx);
        });
    }

    fn bench_reads(bencher: Bencher, store: &Store, lookups: Vec<i64>) {
        let mut lookups = Cycle::new(lookups);
        bencher.counter(ItemsCount::new(READS)).bench_local(|| {
            let tx = store.begin();
            for &id in lookups.take(READS) {
                let row = store.mv.read(tx, &store.row_id(id)).unwrap();
                assert!(black_box(row).is_some());
            }
            store.rollback(tx);
        });
    }

    /// A table of [`KeyedTable`] and the MvStore of its database.
    struct Store {
        table: KeyedTable,
        mv: Arc<MvStore<MvccClock, DynAllocator>>,
        table_id: MVTableId,
        record: ImmutableRecord,
    }

    impl Store {
        fn new(case: Keyed, spare: usize) -> Self {
            let table = KeyedTable::new(case, spare);
            let mv = table.bench.db.get_mv_store().clone().unwrap();
            let root_page = table
                .bench
                .one_value("SELECT rootpage FROM sqlite_schema WHERE name = 't'");
            let table_id = mv.get_table_id_from_root_page(root_page);
            // The same columns as the rows that SQL inserted: the rowid alias is NULL.
            let values = [
                Value::Null,
                Value::from_i64(1),
                Value::Text(Text::new(PAYLOAD)),
            ];
            let record = ImmutableRecord::from_values(&values, values.len()).unwrap();
            Self {
                table,
                mv,
                table_id,
                record,
            }
        }

        fn row_id(&self, id: i64) -> RowID {
            RowID::new(self.table_id, RowKey::Int(id))
        }

        fn row(&self, id: i64) -> Row {
            Row::new_table_row(self.row_id(id), self.record.as_blob()).unwrap()
        }

        fn begin(&self) -> u64 {
            self.mv.begin_tx(self.table.bench.conn.get_pager()).unwrap()
        }

        fn commit(&self, tx: u64) {
            let bench = &self.table.bench;
            let mut commit = self
                .mv
                .commit_tx(tx, &bench.conn, turso_core::MAIN_DB_ID)
                .unwrap();
            while let IOResult::IO(io) = commit.step(&self.mv).unwrap() {
                io.wait(bench.db.io.as_ref()).unwrap();
            }
        }

        fn rollback(&self, tx: u64) {
            let conn = &self.table.bench.conn;
            self.mv
                .rollback_tx(tx, conn.get_pager(), conn, turso_core::MAIN_DB_ID);
        }
    }
}

// --- maintain ------------------------------------------------------------------

mod maintain {
    use super::*;

    /// A checkpoint that writes all rows of the MvStore to the B-tree.
    #[turso_macros::divan_bench_single_call(args = rows(), sample_count = 5, sample_size = 1)]
    fn checkpoint(bencher: Bencher, rows: usize) {
        bench_checkpoint(bencher, rows, |_| {});
    }

    /// A checkpoint after a first checkpoint and updates of 10% of the rows. The
    /// checkpoint merges the new versions with the rows of the B-tree.
    #[turso_macros::divan_bench_single_call(args = rows(), sample_count = 5, sample_size = 1)]
    fn checkpoint_after_updates(bencher: Bencher, rows: usize) {
        bench_checkpoint(bencher, rows, |table| {
            let bench = &table.bench;
            bench.checkpoint();
            let mut stmt = bench
                .conn
                .prepare("UPDATE t SET v = v + 1 WHERE id = ?1")
                .unwrap();
            let updated = Rng::new(16).sample(&table.ids.rows, table.ids.rows.len() / 10);
            bench.transaction("BEGIN", || {
                for id in updated {
                    bench.query(&mut stmt, id);
                }
            });
        });
    }

    /// A checkpoint after all rows were inserted and deleted. The B-tree never had
    /// the rows, so the checkpoint writes nothing, and its garbage collection removes
    /// all entries of the map. Garbage collection outside a checkpoint keeps a deleted
    /// row until a checkpoint writes the delete.
    #[turso_macros::divan_bench_single_call(args = rows(), sample_count = 5, sample_size = 1)]
    fn checkpoint_deleted(bencher: Bencher, rows: usize) {
        bench_checkpoint(bencher, rows, |table| table.bench.execute("DELETE FROM t"));
    }

    /// A checkpoint of `FIXED_ROWS` rows in `tables` tables.
    #[turso_macros::divan_bench_single_call(args = tables(), sample_count = 5, sample_size = 1)]
    fn checkpoint_tables(bencher: Bencher, tables: usize) {
        bencher
            .with_inputs(|| ManyTables::new(tables))
            .bench_local_values(|db| {
                db.bench.checkpoint();
                db
            });
    }

    /// A garbage collection that finds nothing to remove: each row has one version.
    /// So it measures the walk over the map.
    #[turso_macros::divan_bench_single_call(args = rows())]
    fn gc_walk(bencher: Bencher, rows: usize) {
        let table = KeyedTable::new(Keyed::dense(rows), 0);
        bench_gc_walk(bencher, &table.bench, rows);
    }

    /// The walk of [`gc_walk`] over `FIXED_ROWS` rows in `tables` tables.
    #[turso_macros::divan_bench_single_call(args = tables())]
    fn gc_walk_tables(bencher: Bencher, tables: usize) {
        let db = ManyTables::new(tables);
        bench_gc_walk(bencher, &db.bench, FIXED_ROWS);
    }

    /// A garbage collection after all rows were updated. It removes the old version
    /// of each row and keeps the entries of the map.
    #[turso_macros::divan_bench_single_call(args = rows(), sample_count = 5, sample_size = 1)]
    fn gc_updated(bencher: Bencher, rows: usize) {
        bencher
            .counter(ItemsCount::new(rows))
            .with_inputs(|| {
                let table = KeyedTable::new(Keyed::dense(rows), 0);
                // Without this, the commit of the update removes a part of the old
                // versions before the measurement.
                table.bench.execute("PRAGMA mvcc_gc_threshold = -1");
                table.bench.execute("UPDATE t SET v = v + 1");
                let mv = table.bench.db.get_mv_store().clone().unwrap();
                (table, mv)
            })
            .bench_local_values(|(table, mv)| {
                let dropped = mv.drop_unused_row_versions();
                assert!(dropped >= rows, "dropped {dropped} of {rows}");
                (table, mv)
            });
    }

    /// Opens a database whose logical log has `rows` rows, and reads one row. The open
    /// replays the log into the map.
    ///
    /// `sample_size = 1`, because the database must close before the next open. While
    /// a Database is open, an open of the same file gives that Database again.
    #[turso_macros::divan_bench_single_call(args = rows(), sample_count = 5, sample_size = 1)]
    fn recover(bencher: Bencher, rows: usize) {
        let table = KeyedTable::new(Keyed::dense(rows), 0);
        let BenchDb { io, path, db, conn } = table.bench;
        drop(conn);
        drop(db);
        // A close does not checkpoint an MVCC database, so each open replays the log.
        let reopened = BenchDb::open(io.clone(), path.clone());
        assert_eq!(reopened.one_value("SELECT count(*) FROM t"), rows as i64);
        drop(reopened);
        bencher.bench_local(|| {
            let bench = BenchDb::open(io.clone(), path.clone());
            assert_eq!(bench.one_value("SELECT v FROM t WHERE id = 1"), 1);
            bench
        });
    }

    /// Creates 10 tables, inserts 100 rows into each table and drops the tables in
    /// each call. A map that keeps something for each table that ever existed grows
    /// with each call.
    #[turso_macros::divan_bench_single_call]
    fn table_churn(bencher: Bencher) {
        let bench = BenchDb::new();
        let mut next = 0;
        let ids: Vec<i64> = (1..=100).collect();
        bencher.counter(ItemsCount::new(10usize)).bench_local(|| {
            for _ in 0..10 {
                let name = format!("churn{next}");
                next += 1;
                bench.create_table(&name);
                bench.insert_rows(&name, &ids);
                bench.execute(&format!("DROP TABLE {name}"));
            }
        });
    }

    /// Builds a table of `rows` rows for each sample, calls `prepare` on it, and
    /// measures a checkpoint.
    fn bench_checkpoint(bencher: Bencher, rows: usize, prepare: impl Fn(&KeyedTable)) {
        bencher
            .with_inputs(|| {
                let table = KeyedTable::new(Keyed::dense(rows), 0);
                prepare(&table);
                table
            })
            .bench_local_values(|table| {
                table.bench.checkpoint();
                table
            });
    }

    fn bench_gc_walk(bencher: Bencher, bench: &BenchDb, rows: usize) {
        let mv = bench.db.get_mv_store().clone().unwrap();
        // The first collection can remove versions of the schema changes.
        mv.drop_unused_row_versions();
        bencher.counter(ItemsCount::new(rows)).bench_local(|| {
            assert_eq!(mv.drop_unused_row_versions(), 0);
        });
    }
}

// --- cases ---------------------------------------------------------------------

fn rows() -> Vec<usize> {
    list_from_env("MVCC_ROWS_BENCH_ROWS", DEFAULT_ROWS)
}

fn keyed() -> Vec<Keyed> {
    rows()
        .into_iter()
        .flat_map(|rows| ALL_IDS.iter().map(move |&ids| Keyed::new(rows, ids)))
        .collect()
}

fn threaded() -> Vec<Threaded> {
    list_from_env("MVCC_ROWS_BENCH_THREADS", DEFAULT_THREADS)
        .into_iter()
        .map(|threads| Threaded {
            rows: FIXED_ROWS,
            threads,
        })
        .collect()
}

fn with_writers() -> Vec<Threaded> {
    WRITERS
        .iter()
        .map(|&threads| Threaded {
            rows: FIXED_ROWS,
            threads,
        })
        .collect()
}

fn tables() -> Vec<usize> {
    TABLES.to_vec()
}

fn list_from_env(name: &str, default: &[usize]) -> Vec<usize> {
    match std::env::var(name) {
        Ok(list) => list
            .split(',')
            .map(|n| n.trim().parse().unwrap_or_else(|_| panic!("{name}: {n}")))
            .collect(),
        Err(_) => default.to_vec(),
    }
}

/// A table size and a pattern of row ids.
#[derive(Clone, Copy)]
struct Keyed {
    rows: usize,
    ids: Ids,
}

impl Keyed {
    fn new(rows: usize, ids: Ids) -> Self {
        Self { rows, ids }
    }

    fn dense(rows: usize) -> Self {
        Self::new(rows, Ids::Dense)
    }
}

impl fmt::Display for Keyed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.ids, self.rows)
    }
}

/// A table size and a number of threads.
#[derive(Clone, Copy)]
struct Threaded {
    rows: usize,
    threads: usize,
}

impl fmt::Display for Threaded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}t/{}", self.threads, self.rows)
    }
}

/// A pattern of row ids. The module documentation describes each pattern.
#[derive(Clone, Copy)]
#[cfg_attr(
    feature = "codspeed",
    allow(dead_code, reason = "CodSpeed runs only some patterns")
)]
enum Ids {
    Dense,
    Shuffled,
    Sparse,
    Negative,
    Clustered,
}

impl fmt::Display for Ids {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dense => "dense",
            Self::Shuffled => "shuffled",
            Self::Sparse => "sparse",
            Self::Negative => "negative",
            Self::Clustered => "clustered",
        })
    }
}

/// The ids of a table. `rows` are in the table, in the order of their inserts.
/// `spare` are not in the table, and have the same pattern.
struct IdSet {
    rows: Vec<i64>,
    spare: Vec<i64>,
}

impl Ids {
    fn make(self, rows: usize, spare: usize) -> IdSet {
        let mut rng = Rng::new(rows as u64 + 17);
        let total = rows + spare;
        let mut all: Vec<i64> = match self {
            Self::Dense => (1..=total as i64).collect(),
            Self::Negative => (1..=total as i64).map(|i| -i).collect(),
            Self::Shuffled => {
                let mut rows_ids: Vec<i64> = (1..=rows as i64).map(|i| 2 * i).collect();
                rng.shuffle(&mut rows_ids);
                let mut spare_ids: Vec<i64> =
                    (1..=rows.max(spare) as i64).map(|i| 2 * i - 1).collect();
                rng.shuffle(&mut spare_ids);
                spare_ids.truncate(spare);
                rows_ids.extend(spare_ids);
                rows_ids
            }
            Self::Sparse => {
                let mut seen = HashSet::with_capacity(total);
                let mut ids = Vec::with_capacity(total);
                while ids.len() < total {
                    let id = (rng.next() >> 1) as i64;
                    if id > 0 && seen.insert(id) {
                        ids.push(id);
                    }
                }
                ids
            }
            Self::Clustered => {
                const RUN: usize = 64;
                let mut seen = HashSet::new();
                let mut ids = Vec::with_capacity(total + RUN);
                while ids.len() < total {
                    // A multiple of 2^20 below 2^62, so that runs never overlap.
                    let base = ((rng.next() >> 2) & !((1 << 20) - 1)) as i64;
                    if base > 0 && seen.insert(base) {
                        ids.extend(base..base + RUN as i64);
                    }
                }
                ids.truncate(total);
                ids
            }
        };
        let spare = all.split_off(rows);
        IdSet { rows: all, spare }
    }
}

// --- helpers -------------------------------------------------------------------

/// The ids of a table with dense ids.
fn dense_ids(rows: usize) -> Vec<i64> {
    (1..=rows as i64).collect()
}

/// The ids 2, 4, ..., `2 * rows`.
fn even_ids(rows: usize) -> Vec<i64> {
    (1..=rows as i64).map(|i| 2 * i).collect()
}

/// Returns `count` ids from `ids` with a Zipf distribution (s = 0.99). The ranks are
/// in a random order, so that the hot ids are not next to each other.
fn zipf_sample(ids: &[i64], count: usize, rng: &mut Rng) -> Vec<i64> {
    let mut cdf = Vec::with_capacity(ids.len());
    let mut sum = 0.0;
    for rank in 1..=ids.len() {
        sum += 1.0 / (rank as f64).powf(0.99);
        cdf.push(sum);
    }
    let mut ranked = ids.to_vec();
    rng.shuffle(&mut ranked);
    (0..count)
        .map(|_| {
            let rank = cdf.partition_point(|&c| c < rng.unit() * sum);
            ranked[rank.min(ranked.len() - 1)]
        })
        .collect()
}

/// A table `t(id INTEGER PRIMARY KEY, v INTEGER, p TEXT)` with `v = id`.
struct KeyedTable {
    bench: BenchDb,
    ids: IdSet,
}

impl KeyedTable {
    /// Creates the table with `case.rows` rows, and keeps `spare` other ids of the
    /// same pattern.
    fn new(case: Keyed, spare: usize) -> Self {
        let ids = case.ids.make(case.rows, spare);
        let bench = BenchDb::new();
        bench.create_table("t");
        bench.insert_rows("t", &ids.rows);
        Self { bench, ids }
    }
}

/// `FIXED_ROWS` rows in `tables` tables `t0`, `t1`, ... with dense ids.
struct ManyTables {
    bench: BenchDb,
    tables: usize,
    rows_per_table: usize,
}

impl ManyTables {
    fn new(tables: usize) -> Self {
        let bench = BenchDb::new();
        let rows_per_table = FIXED_ROWS / tables;
        let ids = dense_ids(rows_per_table);
        for table in 0..tables {
            let name = format!("t{table}");
            bench.create_table(&name);
            bench.insert_rows(&name, &ids);
        }
        Self {
            bench,
            tables,
            rows_per_table,
        }
    }

    /// Prepares `sql` for each table, with the name of the table in place of `{}`.
    fn prepare_all(&self, sql: &str) -> Vec<Statement> {
        (0..self.tables)
            .map(|table| {
                let sql = sql.replace("{}", &format!("t{table}"));
                self.bench.conn.prepare(sql).unwrap()
            })
            .collect()
    }
}

/// Threads that each run their work once for each call of [`Workers::run`].
struct Workers {
    start: Arc<Barrier>,
    done: Arc<Barrier>,
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl Workers {
    /// Starts `threads` threads. Thread `i` calls `make(i)` once to get its work,
    /// so that its connection and statements are made on that thread and before the
    /// measurement.
    fn spawn<M, W>(threads: usize, make: M) -> Self
    where
        M: Fn(usize) -> W + Send + Sync + 'static,
        W: FnMut() + 'static,
    {
        let make = Arc::new(make);
        let start = Arc::new(Barrier::new(threads + 1));
        let done = Arc::new(Barrier::new(threads + 1));
        let stop = Arc::new(AtomicBool::new(false));
        let handles = (0..threads)
            .map(|thread| {
                let (make, start, done, stop) =
                    (make.clone(), start.clone(), done.clone(), stop.clone());
                std::thread::spawn(move || {
                    let mut work = make(thread);
                    loop {
                        start.wait();
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        abort_on_panic(&mut work);
                        done.wait();
                    }
                })
            })
            .collect();
        Self {
            start,
            done,
            stop,
            handles,
        }
    }

    fn run(&self) {
        self.start.wait();
        self.done.wait();
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.start.wait();
        for handle in self.handles.drain(..) {
            handle.join().unwrap();
        }
    }
}

/// Threads that run their work again and again until they are dropped.
struct Background {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl Background {
    fn spawn<M, W>(threads: usize, make: M) -> Self
    where
        M: Fn(usize) -> W + Send + Sync + 'static,
        W: FnMut() + 'static,
    {
        let make = Arc::new(make);
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(Barrier::new(threads + 1));
        let handles = (0..threads)
            .map(|thread| {
                let (make, stop, ready) = (make.clone(), stop.clone(), ready.clone());
                std::thread::spawn(move || {
                    let mut work = make(thread);
                    ready.wait();
                    while !stop.load(Ordering::Acquire) {
                        abort_on_panic(&mut work);
                    }
                })
            })
            .collect();
        ready.wait();
        Self { stop, handles }
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for handle in self.handles.drain(..) {
            handle.join().unwrap();
        }
    }
}

/// A panic in a worker thread would leave the main thread waiting forever at a
/// barrier. So the process stops after the panic message.
fn abort_on_panic(work: &mut impl FnMut()) {
    if std::panic::catch_unwind(AssertUnwindSafe(work)).is_err() {
        std::process::abort();
    }
}

/// Gives ids from a list in turn, and starts again at the end of the list.
struct Cycle {
    ids: Vec<i64>,
    next: usize,
}

impl Cycle {
    fn new(ids: Vec<i64>) -> Self {
        Self { ids, next: 0 }
    }

    fn take(&mut self, count: usize) -> &[i64] {
        assert!(count <= self.ids.len());
        if self.next + count > self.ids.len() {
            self.next = 0;
        }
        self.next += count;
        &self.ids[self.next - count..self.next]
    }
}

/// xorshift64*. The benchmarks need the same ids in each run, and do not need
/// good random numbers.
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

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// A number in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }

    /// `count` ids from `ids`, with repeats.
    fn sample(&mut self, ids: &[i64], count: usize) -> Vec<i64> {
        (0..count).map(|_| ids[self.below(ids.len())]).collect()
    }
}

/// Each database gets its own file name, because a file name that is open already
/// gives the open Database again.
static NEXT_DB: AtomicUsize = AtomicUsize::new(0);

struct BenchDb {
    io: Arc<MemoryIO>,
    path: String,
    db: Arc<Database>,
    conn: Arc<Connection>,
}

impl BenchDb {
    /// Creates an empty MVCC database.
    fn new() -> Self {
        #[allow(clippy::arc_with_non_send_sync)]
        let io = Arc::new(MemoryIO::new());
        let path = format!("mvcc-rows-{}.db", NEXT_DB.fetch_add(1, Ordering::Relaxed));
        Self::open(io, path)
    }

    fn open(io: Arc<MemoryIO>, path: String) -> Self {
        let db = Database::open_file(io.clone(), &path, Arc::new(SqliteDialect)).unwrap();
        let conn = connect(&db);
        let bench = Self { io, path, db, conn };
        // A database that is MVCC already stays MVCC.
        bench.execute("PRAGMA journal_mode = 'mvcc'");
        // No automatic checkpoint, so all rows stay in the MvStore. This setting is
        // for the database, so it applies to all connections.
        bench.execute("PRAGMA mvcc_checkpoint_threshold = -1");
        // 1 GiB, more than each database, so a checkpoint does not evict pages.
        bench.execute("PRAGMA cache_size = -1048576");
        bench
    }

    fn execute(&self, sql: &str) {
        execute(&self.db, &self.conn, sql);
    }

    /// Runs `f` in a transaction that `begin` starts.
    fn transaction(&self, begin: &str, f: impl FnOnce()) {
        self.execute(begin);
        f();
        self.execute("COMMIT");
    }

    /// Moves all committed rows to the B-tree.
    fn checkpoint(&self) {
        self.execute("PRAGMA wal_checkpoint(TRUNCATE)");
    }

    fn create_table(&self, name: &str) {
        self.execute(&format!(
            "CREATE TABLE {name}(id INTEGER PRIMARY KEY, v INTEGER, p TEXT)"
        ));
    }

    /// Inserts a row for each id, in the order of `ids`, in transactions of
    /// `LARGE_TX` rows.
    fn insert_rows(&self, table: &str, ids: &[i64]) {
        let sql = format!("INSERT INTO {table} VALUES (?1, ?1, '{PAYLOAD}')");
        let mut stmt = self.conn.prepare(sql).unwrap();
        for batch in ids.chunks(LARGE_TX) {
            self.transaction("BEGIN", || {
                for &id in batch {
                    self.query(&mut stmt, id);
                }
            });
        }
    }

    /// Runs `stmt` with `id` as `?1`, and returns the number of rows.
    fn query(&self, stmt: &mut Statement, id: i64) -> usize {
        query(&self.db, stmt, id)
    }

    /// Returns the one integer that `sql` returns.
    fn one_value(&self, sql: &str) -> i64 {
        let mut stmt = self.conn.prepare(sql).unwrap();
        let rows = collect(&self.db, &mut stmt);
        assert!(rows.len() == 1 && rows[0].len() == 1, "{sql}: {rows:?}");
        let value = rows[0][0].to_string();
        value
            .parse()
            .unwrap_or_else(|_| panic!("{sql} returned {value}"))
    }

    /// Returns the lines of `EXPLAIN QUERY PLAN sql`.
    fn plan(&self, sql: &str) -> Vec<String> {
        let mut stmt = self
            .conn
            .prepare(format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        collect(&self.db, &mut stmt)
            .into_iter()
            .map(|row| row[3].to_string())
            .collect()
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
fn query(db: &Database, stmt: &mut Statement, id: i64) -> usize {
    stmt.bind_at(1.try_into().unwrap(), Value::from_i64(id))
        .unwrap();
    drain(db, stmt)
}

/// Steps `stmt` to the end, resets it and returns all rows.
fn collect(db: &Database, stmt: &mut Statement) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    loop {
        match stmt.step().unwrap() {
            StepResult::Row => rows.push(stmt.row().unwrap().get_values().cloned().collect()),
            StepResult::IO | StepResult::Yield | StepResult::Sleep { .. } => db.io.step().unwrap(),
            StepResult::Done => break,
            StepResult::Interrupt | StepResult::Busy => unreachable!(),
        }
    }
    stmt.reset().unwrap();
    rows
}

/// Steps `stmt` to the end, resets it and returns the number of rows.
fn drain(db: &Database, stmt: &mut Statement) -> usize {
    let mut rows = 0;
    loop {
        match stmt.step().unwrap() {
            StepResult::Row => {
                black_box(stmt.row());
                rows += 1;
            }
            StepResult::IO | StepResult::Yield | StepResult::Sleep { .. } => db.io.step().unwrap(),
            StepResult::Done => break,
            StepResult::Interrupt | StepResult::Busy => unreachable!(),
        }
    }
    stmt.reset().unwrap();
    rows
}
