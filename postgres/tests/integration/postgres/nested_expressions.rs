/// tursopg runs each statement on a thread with a 2 MiB stack.
const WORKER_STACK: usize = 2 << 20;

/// The deepest `1+(1+(...))` that the expression depth limit of 100 allows:
/// each level adds two levels of expression.
const DEEPEST_ARITHMETIC: usize = 49;

/// The translator of the PostgreSQL parse tree recurses one time for each
/// level of a nested expression. In a debug build, 44 levels of nested
/// arithmetic overflowed a 2 MiB stack and stopped the process. Each
/// depth up to the limit must give a result.
#[test]
fn nested_arithmetic_up_to_the_depth_limit_runs_on_a_2_mib_stack() {
    on_stack(WORKER_STACK, |conn| {
        for depth in 1..=DEEPEST_ARITHMETIC {
            let sql = format!("SELECT {}1{}", "1+(".repeat(depth), ")".repeat(depth));
            conn.execute(&sql)
                .unwrap_or_else(|err| panic!("depth {depth}: {err}"));
        }
    });
}

/// The text of a function body is parsed when CREATE FUNCTION runs. A body
/// whose parse tree is too deep for the parser gives the depth error of
/// PostgreSQL, 54001, and not an internal error.
#[test]
fn a_function_body_too_deep_for_the_parser_is_a_depth_error() {
    on_stack(WORKER_STACK, |conn| {
        // libpg_query writes no parse tree with more than 640 nested
        // messages, and each `+` adds two.
        let sum = format!("1{}", "+1".repeat(400));
        for sql in [
            format!(
                "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN {sum}; END $$"
            ),
            format!("CREATE FUNCTION g() RETURNS bigint LANGUAGE sql AS 'SELECT {sum}'"),
        ] {
            let err = conn.execute(&sql).unwrap_err();
            assert_eq!(err.sqlstate, "54001", "{}: {err}", &sql[..40]);
            assert_eq!(err.message, "stack depth limit exceeded");
        }
        conn.execute("SELECT 42::bigint").unwrap();
    });
}

fn on_stack(bytes: usize, test: impl FnOnce(&turso_pg::Connection) + Send + 'static) {
    // Open the catalogs before entering the worker, as the server does.
    let (_, db) =
        turso_pg::open_database(":memory:", None, Default::default(), Default::default()).unwrap();
    let conn = turso_pg::Connection::connect(&db).unwrap();
    std::thread::Builder::new()
        .stack_size(bytes)
        .spawn(move || test(&conn))
        .expect("failed to spawn worker thread")
        .join()
        .expect("worker thread panicked");
}
