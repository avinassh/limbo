/// tursopg runs each statement on a thread with a 2 MiB stack.
const WORKER_STACK: usize = 2 << 20;

/// The translator of the PostgreSQL parse tree recurses one time for each
/// level of a nested expression. In a debug build, 44 levels of nested
/// arithmetic overflowed a 2 MiB stack and stopped the process. Each
/// depth up to the limit must give a result.
#[test]
fn nested_arithmetic_up_to_the_depth_limit_runs_on_a_2_mib_stack() {
    on_stack(WORKER_STACK, |conn| {
        // The first addition has height two. Every other addition also
        // needs parentheses around its right operand.
        for depth in 1..=50 {
            let sql = format!("SELECT {}1{}", "1+(".repeat(depth), ")".repeat(depth));
            conn.execute(&sql)
                .unwrap_or_else(|err| panic!("depth {depth}: {err}"));
        }
        let sql = format!("SELECT {}1{}", "1+(".repeat(51), ")".repeat(51));
        assert_eq!(conn.execute(sql).unwrap_err().sqlstate, "54001");
    });
}

/// Issue 10268: tursopg refused more than about 16 nested scalar subqueries,
/// because the decoder of the parse tree stopped at 100 messages. A depth up
/// to the limit of the expression height runs on the stack of a worker.
#[test]
fn scalar_subqueries_run_on_a_worker_stack() {
    on_stack(WORKER_STACK, |conn| {
        for depth in [16, 64] {
            // The cast requires the PostgreSQL parser in the embedded path.
            let sql = format!("SELECT {}", scalar(depth));
            conn.execute(&sql).unwrap();
            conn.inner().execute(&sql).unwrap();
        }
        conn.execute(format!("PREPARE p AS SELECT {}", scalar(64)))
            .unwrap();
        conn.execute("EXECUTE p").unwrap();
        conn.execute(format!("SELECT {} AS x INTO c", scalar(64)))
            .unwrap();
        // A debug build uses more stack for each level, and can stop with the
        // depth error before the height limit.
        match conn.execute(format!("SELECT {}", scalar(99))) {
            Ok(()) => {}
            Err(err) if cfg!(debug_assertions) => assert_eq!(err.sqlstate, "54001", "{err}"),
            Err(err) => panic!("{err}"),
        }
        // The limit of the expression height.
        let err = conn.execute(format!("SELECT {}", scalar(100))).unwrap_err();
        assert_eq!(err.sqlstate, "54001", "{err}");
        // Bison stops at 10,000 levels of its parser stack, with the syntax
        // error of PostgreSQL.
        let err = conn
            .execute(format!("SELECT {}", scalar(10_000)))
            .unwrap_err();
        assert_eq!(err.sqlstate, "42601", "{err}");
        assert!(err.message.starts_with("memory exhausted"), "{err}");
        conn.execute("SELECT 42::bigint").unwrap();
    });
}

#[test]
fn long_union_chain_runs_on_a_worker_stack() {
    on_stack(WORKER_STACK, |conn| {
        for terms in [120, 512] {
            let sql = format!(
                "SELECT count(*) FROM ({}) AS terms",
                vec!["SELECT 1"; terms].join(" UNION ALL ")
            );
            conn.execute(sql).unwrap();
        }
        let too_long = format!(
            "SELECT count(*) FROM ({}) AS terms",
            vec!["SELECT 1"; 1000].join(" UNION ALL ")
        );
        assert_eq!(conn.execute(too_long).unwrap_err().sqlstate, "54001");
        conn.execute("SELECT 42::bigint").unwrap();
    });
}

/// EXISTS lets its query select no columns. The translator gave such a query
/// a column on a copy of the query, at each level.
#[test]
fn nested_exists_can_select_no_columns() {
    on_stack(WORKER_STACK, |conn| {
        conn.execute("CREATE TABLE t (x int)").unwrap();
        let sql = format!(
            "SELECT {}true{}",
            "EXISTS (SELECT FROM t WHERE ".repeat(32),
            ")".repeat(32)
        );
        conn.execute(sql).unwrap();
    });
}

/// Each statement too deep for tursopg gives 54001, and the worker runs the
/// next statement.
#[test]
fn excess_depth_does_not_stop_the_worker() {
    on_stack(WORKER_STACK, |conn| {
        conn.execute("CREATE TABLE t (x int)").unwrap();
        let subquery = scalar(400);
        let sum = format!("{}1{}", "1+(".repeat(1000), ")".repeat(1000));
        for sql in [
            format!("SELECT {}", scalar(100)),
            format!("PREPARE p AS SELECT {subquery}"),
            format!("CREATE POLICY p ON t USING (x = {subquery})"),
            format!("CREATE FUNCTION f() RETURNS bigint LANGUAGE sql AS 'SELECT {subquery}'"),
            format!("CREATE TABLE c (x int DEFAULT {sum})"),
            format!("SELECT {}", scalar(2800)),
        ] {
            let err = conn.execute(&sql).unwrap_err();
            assert_eq!(err.sqlstate, "54001", "{}: {err}", &sql[..24]);
            assert_eq!(err.message, "stack depth limit exceeded");
            conn.execute("SELECT 42::bigint").unwrap();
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

fn scalar(depth: usize) -> String {
    format!("{}1::bigint{}", "(SELECT ".repeat(depth), ")".repeat(depth))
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
