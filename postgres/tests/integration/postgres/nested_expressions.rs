/// tursopg runs each statement on a thread with a 2 MiB stack.
const WORKER_STACK: usize = 2 << 20;

/// The stack of a test that must succeed with a deep statement. libpg_query
/// stops at a limit that it computes from the stack of the thread, and a debug
/// build, or a build for another platform or with coverage, takes more stack
/// for each level than a release build on Linux. In a debug build on Linux,
/// some of these statements need more than 2 MiB.
const ROOMY_STACK: usize = 16 << 20;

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

/// A chain of one operator, as in `1 + 1 + 1`, nests to the left, and each
/// operator is one level of height. The translator counted a second level for
/// each left operand, so a chain stopped at about 50 operators.
#[test]
fn a_chain_of_one_operator_gets_one_level_for_each_operator() {
    on_stack(ROOMY_STACK, |conn| {
        conn.execute("CREATE TABLE t (x int)").unwrap();
        // 100 terms and 99 operators are 100 levels, the height limit.
        let sum = |terms: usize| vec!["1"; terms].join(" + ");
        let product = |terms: usize| vec!["x"; terms].join(" * ");
        let calls = |depth: usize| format!("{}1{}", "abs(".repeat(depth), ")".repeat(depth));
        for sql in [
            format!("SELECT {}", sum(100)),
            format!("SELECT {} FROM t", product(100)),
            format!("SELECT {}", calls(99)),
            format!("CREATE TABLE d (x int DEFAULT {})", sum(100)),
            // The left operand of `>` gets a level of its own.
            format!("CREATE TABLE c (x int CHECK (x + {} > 0))", sum(97)),
        ] {
            conn.execute(&sql)
                .unwrap_or_else(|err| panic!("{}: {err}", &sql[..24]));
        }
        for sql in [
            format!("SELECT {}", sum(101)),
            format!("SELECT {} FROM t", product(101)),
            format!("SELECT {}", calls(100)),
            format!("CREATE TABLE e (x int DEFAULT {})", sum(101)),
        ] {
            let err = conn.execute(&sql).unwrap_err();
            assert_eq!(err.sqlstate, "54001", "{}: {err}", &sql[..24]);
        }
        conn.execute("INSERT INTO d DEFAULT VALUES").unwrap();
        assert_eq!(value(conn, "SELECT x FROM d"), "100");
    });
}

/// The planner refuses a query nested more than 500 levels deep. A chain of
/// CTEs nests in the plan and not in the parse tree, so each build gets to
/// the limit. The PostgreSQL frontend gives 54001, as for each other depth
/// limit, and not the syntax error 42601.
#[test]
fn a_query_nested_past_the_limit_is_a_depth_error() {
    on_stack(ROOMY_STACK, |conn| {
        let chain = |ctes: usize| {
            let links: Vec<String> = (1..=ctes)
                .map(|i| format!("c{i} AS (SELECT x FROM c{})", i - 1))
                .collect();
            format!(
                "WITH c0 AS (SELECT 1 AS x), {} SELECT x FROM c{ctes}",
                links.join(", ")
            )
        };
        assert_eq!(value(conn, &chain(499)), "1");
        let err = conn.execute(chain(500)).unwrap_err();
        assert_eq!(err.sqlstate, "54001", "{err}");
        assert_eq!(
            err.message,
            "Query is nested too deeply (maximum depth 500)"
        );
        conn.execute("SELECT 42::bigint").unwrap();
    });
}

/// PostgreSQL types the operand of BETWEEN once for each of its two
/// comparisons, so each nested BETWEEN doubles the work. 33 levels took all
/// the memory and stopped the process. The typer stops at a budget of copied
/// nodes.
#[test]
fn nested_between_past_the_budget_is_an_error() {
    on_stack(WORKER_STACK, |conn| {
        let between = |depth: usize| {
            format!(
                "SELECT {}true{}",
                "(".repeat(depth),
                " BETWEEN false AND true)".repeat(depth)
            )
        };
        assert_eq!(value(conn, &between(13)), "t");
        for depth in [14, 40] {
            let err = conn.execute(between(depth)).unwrap_err();
            assert_eq!(err.sqlstate, "54001", "{depth}: {err}");
            assert_eq!(err.message, "statement is too complex");
        }
        conn.execute("SELECT 42::bigint").unwrap();
    });
}

/// The passes after the parser walk an expression with recursion, and some
/// copy it. They run on a new stack when little stack is left, so a thread
/// with a small stack gives a result or the depth error, and does not stop
/// the process. The stored expressions have from 15 to 100 terms, as a chain
/// and nested in parentheses: the stack checks refuse a deep expression early,
/// and a pass that has no stack check can still use all of the stack with
/// fewer terms. After a depth error, the test skips the statements that use
/// the object that the failed statement did not make.
///
/// Without the new stacks, this test aborts in a debug build. A release build
/// of the tests unwinds on a panic, and the server aborts, so their frames
/// differ: in a release build, only the server aborts without the new stacks.
#[test]
fn stored_expressions_on_a_small_stack_give_a_result_or_a_depth_error() {
    let sum = |terms: usize, term: &str| vec![term; terms].join(" + ");
    // `1 + (1 + (...))`: each term in parentheses is a level more than a
    // term of a chain, so the tree is deeper for the same number of terms.
    let nested = |terms: usize, term: &str| {
        format!(
            "{}{term}{}",
            format!("{term} + (").repeat(terms - 1),
            ")".repeat(terms - 1)
        )
    };
    let mut shapes = Vec::new();
    for n in [15, 20, 25, 30, 40, 45, 48, 51, 100] {
        shapes.push((sum(n, "1"), sum(n, "x")));
    }
    for n in [15, 20, 25, 30, 40, 45, 48, 51] {
        shapes.push((nested(n, "1"), nested(n, "x")));
    }
    let mut groups = Vec::new();
    for (k, (constant, column)) in shapes.iter().enumerate() {
        groups.push(vec![
            format!("CREATE TABLE d{k} (x int DEFAULT {constant}, z int)"),
            format!("INSERT INTO d{k} (z) VALUES (1)"),
            format!("ALTER TABLE d{k} RENAME COLUMN x TO y"),
            format!("ALTER TABLE d{k} RENAME TO e{k}"),
        ]);
        groups.push(vec![
            format!("CREATE TABLE g{k} (x int)"),
            format!("CREATE INDEX i{k} ON g{k} (({column}))"),
            format!("INSERT INTO g{k} VALUES (1)"),
        ]);
        groups.push(vec![
            format!("CREATE DOMAIN n{k} AS int DEFAULT {constant}"),
            format!("CREATE TABLE v{k} (x n{k})"),
            format!("INSERT INTO v{k} DEFAULT VALUES"),
        ]);
    }
    // The body of a function in place of its call can be at most 48 levels deep.
    for n in [15, 20, 25, 30, 40, 45, 48] {
        groups.push(vec![
            format!(
                "CREATE FUNCTION f{n}() RETURNS int LANGUAGE sql AS 'SELECT {}'",
                sum(n, "1")
            ),
            format!("SELECT f{n}()"),
        ]);
    }
    groups.push(vec![
        format!("CREATE TABLE c (x int CHECK (x + {} > 0))", sum(97, "1")),
        "INSERT INTO c VALUES (1)".to_string(),
    ]);
    groups.push(vec![
        format!(
            "CREATE TABLE s (x int, y int GENERATED ALWAYS AS ({}) STORED)",
            sum(100, "x")
        ),
        "INSERT INTO s (x) VALUES (1)".to_string(),
        format!("CREATE POLICY p ON s USING (x = {})", scalar(64)),
    ]);
    groups.push(vec![
        format!(
            "CREATE DOMAIN m AS int CHECK (VALUE + {} > 0)",
            sum(97, "1")
        ),
        "CREATE TABLE w (x m)".to_string(),
        "INSERT INTO w VALUES (1)".to_string(),
    ]);
    // A debug build needs more than 128 KiB of stack for each statement, and
    // its frames differ more between platforms, so it starts at 192 KiB.
    let stacks: &[usize] = if cfg!(debug_assertions) {
        &[192, 256, 384, 512, 640, 896]
    } else {
        &[128, 160, 192, 256, 384, 512, 640]
    };
    for &kib in stacks {
        let groups = groups.clone();
        // The server opens the database on the thread of the connection, with its options.
        on_thread(kib << 10, move || {
            let (_io, db) = turso_pg::open_database(
                ":memory:",
                None,
                Default::default(),
                turso_pg::tursopg_database_opts(),
            )
            .unwrap();
            let conn = turso_pg::Connection::connect(&db).unwrap();
            for group in groups {
                for sql in group {
                    if let Err(err) = conn.execute(&sql) {
                        assert_eq!(err.sqlstate, "54001", "{kib} KiB, {}: {err}", &sql[..24]);
                        break;
                    }
                }
            }
            conn.execute("SELECT 42::bigint").unwrap();
        });
    }
}

/// A database that a thread with a big stack wrote opens on a thread with a
/// small stack: the stored text of each object is read again on a thread of
/// its own, and the passes after the parser get a new stack. Each object
/// loads and works as before.
#[test]
fn stored_objects_load_on_a_thread_with_a_small_stack() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deep.db").to_str().unwrap().to_string();
    let sum = |terms: usize, term: &str| vec![term; terms].join(" + ");
    let statements = vec![
        format!(
            "CREATE TABLE c (x int DEFAULT {}, y int CHECK (y + {} > 0), \
             z int GENERATED ALWAYS AS (x + {}) STORED)",
            sum(100, "1"),
            sum(97, "1"),
            sum(99, "1")
        ),
        format!("CREATE INDEX i ON c (({}))", sum(100, "y")),
        format!(
            "CREATE DOMAIN n AS int DEFAULT {} CHECK (VALUE + {} > 0)",
            sum(100, "1"),
            sum(97, "1")
        ),
        "CREATE TABLE v (x n)".to_string(),
        format!(
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT {}'",
            sum(48, "1")
        ),
        "CREATE TABLE t (x bigint)".to_string(),
        "INSERT INTO t VALUES (1), (2)".to_string(),
        format!("CREATE POLICY p ON t USING (x = {})", scalar(64)),
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY".to_string(),
        "CREATE ROLE r".to_string(),
        "GRANT SELECT ON t TO r".to_string(),
    ];
    let create = path.clone();
    on_thread(ROOMY_STACK, move || {
        let (_io, db) =
            turso_pg::open_database(&create, None, Default::default(), Default::default()).unwrap();
        let conn = turso_pg::Connection::connect(&db).unwrap();
        for sql in statements {
            conn.execute(&sql)
                .unwrap_or_else(|err| panic!("{}: {err}", &sql[..24]));
        }
        conn.close().unwrap();
    });
    on_thread(256 << 10, move || {
        let (_io, db) =
            turso_pg::open_database(&path, None, Default::default(), Default::default()).unwrap();
        let conn = turso_pg::Connection::connect(&db).unwrap();
        conn.execute("INSERT INTO c (y) VALUES (1)").unwrap();
        assert_eq!(value(&conn, "SELECT x || ',' || z FROM c"), "100,199");
        let err = conn.execute("INSERT INTO c (y) VALUES (-200)").unwrap_err();
        assert_eq!(err.sqlstate, "23514", "{err}");
        conn.execute("INSERT INTO v DEFAULT VALUES").unwrap();
        assert_eq!(value(&conn, "SELECT x FROM v"), "100");
        assert_eq!(value(&conn, "SELECT f()"), "48");
        conn.execute("SET ROLE r").unwrap();
        assert_eq!(value(&conn, "SELECT count(*) FROM t"), "1");
        conn.close().unwrap();
    });
}

/// Issue 10268: tursopg refused more than about 16 nested scalar subqueries,/// Issue 10268: tursopg refused more than about 16 nested scalar subqueries,
/// because the decoder of the parse tree stopped at 100 messages. A depth up
/// to the limit of the expression height runs.
#[test]
fn scalar_subqueries_up_to_the_height_limit_run() {
    on_stack(ROOMY_STACK, |conn| {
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
        // 99 subqueries and the constant are 100 levels, the height limit.
        // The cast of `scalar` would add a level.
        let uncast = |depth| format!("SELECT {}1{}", "(SELECT ".repeat(depth), ")".repeat(depth));
        conn.execute(uncast(99)).unwrap();
        let err = conn.execute(uncast(100)).unwrap_err();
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

/// A chain of UNION ALL nests to the left in the parse tree: each term adds
/// one message. A chain up to the limit of the parse tree runs. A longer chain
/// gives 54001, and the worker goes on.
#[test]
fn long_union_chain_runs() {
    on_stack(ROOMY_STACK, |conn| {
        let chain = |terms: usize| vec!["SELECT 1"; terms].join(" UNION ALL ");
        for terms in [120, 512, 800] {
            conn.execute(format!("SELECT count(*) FROM ({}) AS terms", chain(terms)))
                .unwrap();
        }
        // libpg_query writes no parse tree with more than 4096 nested
        // messages. A chain of `n` terms at the top of a statement has
        // `n + 7`. libpg_query stops at 2 MiB of its own stack, and in a debug
        // build, where C code has no optimization, this chain takes more, so
        // a debug build gives the depth error. The chains of 800 terms above
        // run in each build.
        match conn.execute(chain(4096 - 8)) {
            Ok(()) => {}
            Err(err) if cfg!(debug_assertions) => assert_eq!(err.sqlstate, "54001", "{err}"),
            Err(err) => panic!("{err}"),
        }
        let err = conn.execute(chain(4096 - 7)).unwrap_err();
        assert_eq!(err.sqlstate, "54001", "{err}");
        assert_eq!(err.message, "stack depth limit exceeded");
        conn.execute("SELECT 42::bigint").unwrap();
    });
}

/// The check of a WITH RECURSIVE query walks the parse tree with recursion,
/// one level for each term of a UNION ALL chain. In a debug build, a chain of
/// 1000 terms overflowed a 2 MiB stack and stopped the process.
#[test]
fn long_union_chain_in_a_recursive_query_runs() {
    on_stack(ROOMY_STACK, |conn| {
        for terms in [1000, 2000] {
            let sql = format!(
                "WITH RECURSIVE r(a) AS ({} UNION ALL SELECT a + 1 FROM r WHERE a < 3) \
                 SELECT count(*) FROM r",
                vec!["SELECT 1"; terms].join(" UNION ALL ")
            );
            match conn.execute(sql) {
                Ok(()) => {}
                // As for the chain of 4088 terms in `long_union_chain_runs`.
                Err(err) if cfg!(debug_assertions) && terms > 1000 => {
                    assert_eq!(err.sqlstate, "54001", "{err}")
                }
                Err(err) => panic!("{terms}: {err}"),
            }
        }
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
        // libpg_query writes no parse tree with more than 4096 nested
        // messages, and each `+` adds two.
        let sum = format!("1{}", "+1".repeat(2100));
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

/// The frontend rewrites some statements before it runs them: it merges a
/// UNIQUE constraint into the PRIMARY KEY, prints the stored text of a policy,
/// a domain or a table, and runs the elements of CREATE SCHEMA and the
/// arguments of EXECUTE as SQL. These steps change the parse tree in place.
/// A copy of a deep tree would overflow the stack of a debug build.
#[test]
fn statements_that_the_frontend_rewrites_run() {
    on_stack(ROOMY_STACK, |conn| {
        conn.execute("CREATE TABLE t (x int)").unwrap();
        conn.execute(format!("CREATE POLICY p ON t USING (x = {})", scalar(80)))
            .unwrap();
        let sum = |terms: usize| vec!["1"; terms].join(" + ");
        conn.execute(format!("CREATE TABLE r (y int DEFAULT {})", sum(40)))
            .unwrap();
        conn.execute("ALTER TABLE r RENAME COLUMN y TO z").unwrap();
        conn.execute("PREPARE q(bigint) AS SELECT $1").unwrap();
        for sql in [
            format!(
                "CREATE TABLE c (y int PRIMARY KEY UNIQUE DEFAULT {})",
                sum(300)
            ),
            format!("CREATE DOMAIN d AS int DEFAULT {}", sum(300)),
            format!(
                "CREATE SCHEMA s CREATE TABLE c (y int DEFAULT {})",
                sum(250)
            ),
            format!("EXECUTE q({})", sum(300)),
        ] {
            let err = conn.execute(&sql).unwrap_err();
            assert_eq!(err.sqlstate, "54001", "{}: {err}", &sql[..24]);
            conn.execute("SELECT 42::bigint").unwrap();
        }
    });
}

/// Some checks read a copy of the parse tree as JSON: the search for type
/// names in a statement that stores its text, and the check of WITH
/// RECURSIVE. The copy and its walks recurse for each level. Without a check
/// of the stack, 150 nested scalar subqueries overflowed the stack of a
/// debug build.
#[test]
fn statements_that_are_read_as_json_run_on_a_worker_stack() {
    on_stack(WORKER_STACK, |conn| {
        conn.execute("CREATE TABLE t (x bigint)").unwrap();
        let deep = scalar(150);
        // A domain and a DEFAULT refuse a subquery with 0A000, as PostgreSQL
        // does. A release build has enough stack to get to that check.
        for (sql, refusal) in [
            (format!("CREATE POLICY p ON t USING (x = {deep})"), None),
            (format!("CREATE TABLE c (y bigint CHECK (y = {deep}))"), None),
            (format!("CREATE INDEX i ON t (x) WHERE x = {deep}"), None),
            (
                format!("CREATE DOMAIN d AS bigint CHECK (VALUE = {deep})"),
                Some("0A000"),
            ),
            (
                format!("ALTER TABLE t ALTER COLUMN x SET DEFAULT {deep}"),
                Some("0A000"),
            ),
            (
                format!(
                    "WITH RECURSIVE r(a) AS (SELECT {deep} UNION ALL SELECT a + 1 FROM r WHERE a < 3) \
                     SELECT count(*) FROM r"
                ),
                None,
            ),
        ] {
            let err = conn.execute(&sql).unwrap_err();
            assert!(
                err.sqlstate == "54001" || Some(err.sqlstate) == refusal,
                "{}: {err}",
                &sql[..24]
            );
            conn.execute("SELECT 42::bigint").unwrap();
        }
    });
}

/// A policy is parsed a second time to check its stored text. On a stack
/// that is smaller than the stack of a worker, it gives a result or the
/// depth error.
#[test]
fn a_small_stack_can_prepare_a_policy_or_return_a_depth_error() {
    for kib in [192, 240] {
        on_stack(kib << 10, |conn| {
            conn.execute("CREATE TABLE t (x int)").unwrap();
            for depth in [4, 12, 16, 40, 80] {
                let sql = format!("CREATE POLICY p ON t USING (x = {})", scalar(depth));
                if let Err(err) = conn.prepare(sql) {
                    assert_eq!(err.sqlstate, "54001", "depth {depth}: {err}");
                }
            }
            conn.execute("SELECT 42::bigint").unwrap();
        });
    }
}

fn scalar(depth: usize) -> String {
    format!("{}1::bigint{}", "(SELECT ".repeat(depth), ")".repeat(depth))
}

/// The first column of the first row of `sql`, as a client receives it.
fn value(conn: &turso_pg::Connection, sql: &str) -> String {
    crate::common::query_output_texts(conn, sql)[0][0]
        .clone()
        .unwrap()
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
