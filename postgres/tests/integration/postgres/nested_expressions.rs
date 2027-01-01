use std::sync::Arc;
use turso_core::{Database, MemoryIO, OpenOptions};

/// tursopg runs each statement on a thread with a 2 MiB stack.
const WORKER_STACK: usize = 2 << 20;

/// The deepest `1+(1+(...))` that the expression depth limit of 100 allows:
/// each level adds two levels of expression.
const DEEPEST_ARITHMETIC: usize = 49;

/// The deepest `1+(1+(...))` that pg_query's protobuf decoder reads. Deeper gives 0A000.
const DEEPEST_DECODED_ARITHMETIC: usize = 46;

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

/// The translator writes one level for each field of a chain of field
/// selections, and the passes after it recurse one time for each level. A
/// chain higher than the height limit gives 54001.
#[test]
fn a_long_chain_of_field_selections_is_a_depth_error() {
    on_stack(WORKER_STACK, |conn| {
        conn.execute("CREATE TABLE t (x int)").unwrap();
        let err = conn.execute("SELECT (1).a").unwrap_err();
        assert_eq!(err.sqlstate, "42809", "{err}");
        for sql in [
            format!("SELECT (1){}", ".a".repeat(2000)),
            format!("SELECT (t){} FROM t", ".x".repeat(10_000)),
        ] {
            let err = conn.execute(&sql).unwrap_err();
            assert_eq!(err.sqlstate, "54001", "{err}");
        }
        conn.execute("SELECT 42::bigint").unwrap();
    });
}

/// The typer makes a list of OR for an IN list, and a list of AND or OR for
/// a comparison of two rows. A long list is a tree of halves, as the
/// translator writes a list.
#[test]
fn long_lists_that_the_typer_makes_run_on_a_worker_stack() {
    on_stack(WORKER_STACK, |conn| {
        conn.execute("CREATE TABLE t (x int)").unwrap();
        conn.execute("INSERT INTO t VALUES (1)").unwrap();
        let rows = vec!["(1,1)"; 5000].join(", ");
        let columns = vec!["x"; 5000].join(", ");
        let fields = vec!["1"; 1664].join(", ");
        for sql in [
            format!("SELECT (1,1) IN ({rows})"),
            format!("SELECT 1 IN ({columns}) FROM t"),
            format!("SELECT ROW({fields}) = ROW({fields})"),
            format!("SELECT ROW({fields}) <> ROW({fields})"),
            format!("SELECT ROW({fields}) IS DISTINCT FROM ROW({fields})"),
        ] {
            conn.execute(&sql)
                .unwrap_or_else(|err| panic!("{}: {err}", &sql[..30]));
        }
    });
}

fn on_stack(bytes: usize, test: impl FnOnce(&turso_pg::Connection) + Send + 'static) {
    // Open the catalogs before entering the worker, as the server does.
    let (_, db) =
        turso_pg::open_database(":memory:", None, Default::default(), Default::default()).unwrap();
    let conn = turso_pg::Connection::connect(&db).unwrap();
    on_thread(bytes, move || test(&conn));
}

fn on_thread(bytes: usize, test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(bytes)
        .spawn(test)
        .expect("failed to spawn worker thread")
        .join()
        .expect("worker thread panicked");
}
