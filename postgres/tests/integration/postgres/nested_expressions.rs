use std::sync::Arc;
use turso_core::{Database, MemoryIO, OpenOptions};

/// tursopg runs each statement on a thread with a 2 MiB stack.
const WORKER_STACK: usize = 2 << 20;

/// The deepest `1+(1+(...))` that the parser reads. Deeper gives 0A000.
/// pg_query's protobuf decoder reads at most 100 nested messages, two for
/// each level of the sum and some for the statement around it. The
/// pg_parser path refuses a tree deeper than 100 levels, one for each level
/// of the sum and some for the statement around it.
const DEEPEST_DECODED_ARITHMETIC: usize = if cfg!(feature = "pg_parser") { 94 } else { 46 };

/// The deepest `1+(1+(...))` that the test runs: three levels deeper than
/// the parser reads.
const DEEPEST_ARITHMETIC: usize = DEEPEST_DECODED_ARITHMETIC + 3;

/// The translator of the PostgreSQL parse tree recurses one time for each
/// level of a nested expression. In a debug build, 44 levels of nested
/// arithmetic overflowed a 2 MiB stack and stopped the process. Each
/// depth up to the limit must give a result.
#[test]
fn nested_arithmetic_up_to_the_depth_limit_runs_on_a_2_mib_stack() {
    std::thread::Builder::new()
        .stack_size(WORKER_STACK)
        .spawn(|| {
            let db = Database::open(
                Arc::new(MemoryIO::new()),
                ":memory:",
                OpenOptions::new(Arc::new(turso_pg::PostgresDialect)),
            )
            .unwrap();
            let conn = turso_pg::Connection::connect(&db).unwrap();
            for depth in 1..=DEEPEST_ARITHMETIC {
                let sql = format!("SELECT {}1{}", "1+(".repeat(depth), ")".repeat(depth));
                match conn.execute(&sql) {
                    Ok(_) => assert!(depth <= DEEPEST_DECODED_ARITHMETIC, "depth {depth}"),
                    Err(err) if depth > DEEPEST_DECODED_ARITHMETIC => {
                        assert_eq!(err.sqlstate, "0A000", "depth {depth}: {err}")
                    }
                    Err(err) => panic!("depth {depth}: {err}"),
                }
            }
        })
        .expect("failed to spawn worker thread")
        .join()
        .expect("worker thread panicked");
}
