use super::*;

#[test]
fn a_parameter_has_the_type_that_is_declared_for_it() {
    let int4 = ast::Type {
        namespace: None,
        name: "int4".to_string(),
        size: None,
        array_dimensions: 0,
    };
    let parsed = crate::parse("SELECT $1, $2, $3").unwrap();
    let translated = PostgreSQLTranslator::new()
        .with_parameter_types(vec![int4.clone()])
        .translate(&parsed)
        .unwrap();
    let ast::Stmt::Select(select) = translated else {
        panic!("a SELECT translates to a SELECT");
    };
    let ast::OneSelect::Select { columns, .. } = select.body.select else {
        panic!("a plain SELECT");
    };
    let kinds = columns
        .iter()
        .map(|column| match column {
            ast::ResultColumn::Expr(expr, _) => match expr.as_ref() {
                ast::Expr::Parameter(parameter) => parameter.custom_type().cloned(),
                other => panic!("not a parameter: {other:?}"),
            },
            other => panic!("not an expression: {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(kinds, vec![Some(int4), None, None]);
}

#[test]
fn frontend_stmt_names_each_kind_the_frontend_runs() {
    let kind = |sql: &str| {
        let parsed = crate::parse(sql).unwrap();
        frontend_stmt(sql, &parsed).unwrap().map(|stmt| match stmt {
            FrontendStmt::Set(_) => "set",
            FrontendStmt::SetTransaction => "set transaction",
            FrontendStmt::Show(_) => "show",
            FrontendStmt::ResetAll => "reset all",
            FrontendStmt::DiscardAll => "discard all",
            FrontendStmt::CreateSchema(_) => "create schema",
            FrontendStmt::DropSchema(_) => "drop schema",
            FrontendStmt::DropRelations(_) => "drop relations",
            FrontendStmt::CreateFunction(_) => "create function",
            FrontendStmt::DropFunction(_) => "drop function",
            FrontendStmt::Truncate(_) => "truncate",
            FrontendStmt::RefreshMatview(_) => "refresh matview",
            FrontendStmt::CommentOn(_) => "comment on",
            FrontendStmt::Grant(_) => "grant",
            FrontendStmt::CopyFrom(_) => "copy from",
            FrontendStmt::CopyTo(_) => "copy to",
            FrontendStmt::Prepare(_) => "prepare",
            FrontendStmt::Deallocate(_) => "deallocate",
        })
    };
    for (sql, want) in [
        ("SET search_path TO app", "set"),
        ("RESET search_path", "set"),
        (
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            "set transaction",
        ),
        ("SHOW search_path", "show"),
        ("RESET ALL", "reset all"),
        ("DISCARD ALL", "discard all"),
        ("CREATE SCHEMA IF NOT EXISTS app", "create schema"),
        ("DROP SCHEMA app CASCADE", "drop schema"),
        (
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "create function",
        ),
        ("DROP FUNCTION IF EXISTS app.f(int)", "drop function"),
        ("TRUNCATE a, b", "truncate"),
        ("REFRESH MATERIALIZED VIEW mv", "refresh matview"),
        ("COMMENT ON TABLE t IS 'x'", "comment on"),
        ("GRANT SELECT ON t TO alice", "grant"),
        ("REVOKE SELECT ON t FROM alice", "grant"),
        ("COPY t FROM '/tmp/t.csv'", "copy from"),
        ("COPY t TO STDOUT", "copy to"),
    ] {
        assert_eq!(kind(sql), Some(want), "{sql}");
    }
    for sql in ["SELECT 1", "CREATE TABLE t (id int)", "DROP TABLE t"] {
        assert_eq!(kind(sql), None, "{sql}");
    }
}

#[test]
fn create_sequence_as_type_bounds_the_range() {
    let bounds = |sql: &str| {
        let stmt = PostgreSQLTranslator::new()
            .translate(&crate::parse(sql).unwrap())
            .unwrap();
        let ast::Stmt::CreateSequence {
            min_value,
            max_value,
            ..
        } = stmt
        else {
            panic!("expected CREATE SEQUENCE, got {stmt:?}");
        };
        (min_value, max_value)
    };
    assert_eq!(
        bounds("CREATE SEQUENCE s AS integer START WITH 1"),
        (None, Some(i32::MAX as i64))
    );
    assert_eq!(
        bounds("CREATE SEQUENCE s AS smallint INCREMENT BY -1"),
        (Some(i16::MIN as i64), None)
    );
    assert_eq!(
        bounds("CREATE SEQUENCE s AS integer MAXVALUE 10"),
        (None, Some(10))
    );
    assert_eq!(
        bounds("CREATE SEQUENCE s AS bigint"),
        (None, Some(i64::MAX))
    );
    let err = PostgreSQLTranslator::new()
        .translate(&crate::parse("CREATE SEQUENCE s AS smallint MAXVALUE 100000").unwrap())
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "MAXVALUE (100000) is out of range for sequence data type smallint"
    );
    let err = PostgreSQLTranslator::new()
        .translate(&crate::parse("CREATE SEQUENCE s AS numeric").unwrap())
        .unwrap_err()
        .to_string();
    assert_eq!(err, "sequence type must be smallint, integer, or bigint");
}

#[test]
fn from_column_alias_lists_rename_columns() {
    let translate = |sql: &str| {
        PostgreSQLTranslator::new()
            .translate(&crate::parse(sql).unwrap())
            .map(|stmt| stmt.to_string())
    };
    for (sql, expected) in [
            (
                "SELECT * FROM (SELECT 1, 2) AS s(p, q)",
                "SELECT * FROM (WITH s (p, q) AS (SELECT 1, 2) SELECT * FROM s) s",
            ),
            (
                "SELECT * FROM (VALUES (1, 2)) AS v(a)",
                "SELECT * FROM (WITH v (a, column2) AS (VALUES (1, 2)) SELECT * FROM v) v",
            ),
            (
                "SELECT * FROM (SELECT * FROM v) AS v(a)",
                "SELECT * FROM (WITH __column_alias_list_0 (a) AS (SELECT * FROM v) SELECT * FROM __column_alias_list_0) v",
            ),
            (
                "SELECT g.n FROM generate_series(1, 3) AS g(n)",
                "SELECT g.n FROM LATERAL (SELECT value n FROM main.generate_series (1, 3)) g",
            ),
            (
                "SELECT g FROM generate_series(1, 3) g",
                "SELECT g FROM LATERAL (SELECT value g FROM main.generate_series (1, 3)) g",
            ),
            (
                "SELECT * FROM generate_series(1, 3)",
                "SELECT * FROM LATERAL (SELECT value generate_series FROM main.generate_series (1, 3)) generate_series",
            ),
        ] {
            assert_eq!(translate(sql).unwrap(), expected, "{sql}");
        }
    for (sql, error) in [
        (
            "SELECT * FROM (SELECT 1) AS s(a, b)",
            "table \"s\" has 1 columns available but 2 columns specified",
        ),
        (
            "SELECT * FROM generate_series(1, 3) AS g(a, b)",
            "table \"g\" has 1 columns available but 2 columns specified",
        ),
    ] {
        assert_eq!(translate(sql).unwrap_err().to_string(), error, "{sql}");
    }
}

#[test]
fn row_constructors_become_row_values() {
    let translate = |sql: &str| {
        PostgreSQLTranslator::new()
            .translate(&crate::parse(sql).unwrap())
            .map(|stmt| stmt.to_string())
    };
    for (sql, expected) in [
        ("SELECT (1, 2) = (1, 2)", "SELECT (1, 2) = (1, 2)"),
        ("SELECT ROW(1, 2) = ROW(1, 2)", "SELECT (1, 2) = (1, 2)"),
    ] {
        assert_eq!(translate(sql).unwrap(), expected, "{sql}");
    }
    for sql in ["SELECT ROW(1) = 1", "SELECT ROW() = ROW()"] {
        assert_eq!(
            translate(sql).unwrap_err().to_string(),
            "a ROW constructor with fewer than two values is not supported",
            "{sql}"
        );
    }
}

#[test]
fn create_index_keeps_table_schema() {
    let parsed = crate::parse("CREATE INDEX i ON s.t (a)").unwrap();
    let stmt = PostgreSQLTranslator::new().translate(&parsed).unwrap();
    let ast::Stmt::CreateIndex { idx_name, .. } = stmt else {
        panic!("expected CREATE INDEX, got {stmt:?}");
    };
    assert_eq!(idx_name.namespace.as_ref().map(|n| n.as_str()), Some("s"));
    assert_eq!(idx_name.name.as_str(), "i");
}

#[test]
fn test_type_mapping() {
    let no_params: &[i64] = &[];
    let s = PgTypeMapping::scalar;
    let a = PgTypeMapping::array;

    // Base types (no Turso custom type)
    assert_eq!(map_pg_type("INTEGER", no_params), Some(s("int4")));
    assert_eq!(map_pg_type("SERIAL", no_params), Some(s("int4")));
    assert_eq!(map_pg_type("REAL", no_params), Some(s("float4")));
    assert_eq!(map_pg_type("FLOAT4", no_params), Some(s("float4")));
    assert_eq!(map_pg_type("FLOAT8", no_params), Some(s("float8")));
    assert_eq!(
        map_pg_type("DOUBLE PRECISION", no_params),
        Some(s("float8"))
    );
    assert_eq!(map_pg_type("TEXT", no_params), Some(s("TEXT")));
    assert_eq!(map_pg_type("BLOB", no_params), Some(s("BLOB")));

    // Turso custom type equivalents
    assert_eq!(map_pg_type("BOOLEAN", no_params), Some(s("boolean")));
    assert_eq!(map_pg_type("SMALLINT", no_params), Some(s("smallint")));
    assert_eq!(map_pg_type("BIGINT", no_params), Some(s("bigint")));
    assert_eq!(map_pg_type("UUID", no_params), Some(s("uuid")));
    assert_eq!(map_pg_type("DATE", no_params), Some(s("date")));
    assert_eq!(map_pg_type("TIME", no_params), Some(s("time")));
    assert_eq!(map_pg_type("TIMESTAMP", no_params), Some(s("timestamp")));
    assert_eq!(
        map_pg_type("TIMESTAMPTZ", no_params),
        Some(s("timestamptz"))
    );
    assert_eq!(map_pg_type("BYTEA", no_params), Some(s("bytea")));
    assert_eq!(map_pg_type("INET", no_params), Some(s("inet")));
    assert_eq!(map_pg_type("JSON", no_params), Some(s("json")));
    assert_eq!(map_pg_type("JSONB", no_params), Some(s("jsonb")));

    // Parametric types — base name + params separated
    assert_eq!(
        map_pg_type("VARCHAR", &[100]),
        Some(PgTypeMapping::with_params("varchar", vec![100]))
    );
    assert_eq!(map_pg_type("VARCHAR", no_params), Some(s("varchar")));
    assert_eq!(
        map_pg_type("NUMERIC", &[10, 2]),
        Some(PgTypeMapping::with_params("numeric", vec![10, 2]))
    );
    assert_eq!(
        map_pg_type("NUMERIC", &[10]),
        Some(PgTypeMapping::with_params("numeric", vec![10, 0]))
    );
    assert_eq!(map_pg_type("NUMERIC", no_params), Some(s("numeric")));

    // Network types → custom types
    assert_eq!(map_pg_type("CIDR", no_params), Some(s("cidr")));
    assert_eq!(map_pg_type("MACADDR", no_params), Some(s("macaddr")));
    assert_eq!(map_pg_type("MACADDR8", no_params), Some(s("macaddr8")));

    // Array types → base type + dimensions
    assert_eq!(map_pg_type("INTEGER[]", no_params), Some(a("int4", 1)));
    assert_eq!(map_pg_type("TEXT[]", no_params), Some(a("TEXT", 1)));
    assert_eq!(map_pg_type("TEXT[][]", no_params), Some(a("TEXT", 2)));
    assert_eq!(map_pg_type("BOOLEAN[]", no_params), Some(a("boolean", 1)));
    assert_eq!(map_pg_type("BIGINT[]", no_params), Some(a("bigint", 1)));
    assert_eq!(map_pg_type("VARCHAR[]", no_params), Some(a("varchar", 1)));
    // PG internal array notation
    assert_eq!(map_pg_type("_int4", no_params), Some(a("int4", 1)));
    assert_eq!(map_pg_type("_text", no_params), Some(a("TEXT", 1)));

    // Unknown types pass through as-is (for user-defined enums etc.)
    assert_eq!(
        map_pg_type("SOMECUSTOMTYPE", no_params),
        Some(s("somecustomtype"))
    );
}

#[test]
fn test_varchar_column_type() {
    let translator = PostgreSQLTranslator::new();
    let sql = "CREATE TABLE t(f1 varchar(4))";
    let parse_result = crate::parse(sql).unwrap();
    let stmt = translator.translate(&parse_result).unwrap();
    if let ast::Stmt::CreateTable { body, .. } = &stmt {
        if let ast::CreateTableBody::ColumnsAndConstraints { columns, .. } = body {
            let col = &columns[0];
            let col_type = col.col_type.as_ref().unwrap();
            assert_eq!(col_type.name, "varchar");
            assert!(
                matches!(col_type.size, Some(ast::TypeSize::MaxSize(_))),
                "expected MaxSize, got {:?}",
                col_type.size
            );
        } else {
            panic!("expected ColumnsAndConstraints");
        }
    } else {
        panic!("expected CreateTable, got {stmt:?}");
    }
}

#[test]
fn test_numeric_column_type() {
    let translator = PostgreSQLTranslator::new();
    let sql = "CREATE TABLE t(f1 numeric(10, 2))";
    let parse_result = crate::parse(sql).unwrap();
    let stmt = translator.translate(&parse_result).unwrap();
    if let ast::Stmt::CreateTable { body, .. } = &stmt {
        if let ast::CreateTableBody::ColumnsAndConstraints { columns, .. } = body {
            let col = &columns[0];
            let col_type = col.col_type.as_ref().unwrap();
            assert_eq!(col_type.name, "numeric");
            assert!(
                matches!(col_type.size, Some(ast::TypeSize::TypeSize(_, _))),
                "expected TypeSize, got {:?}",
                col_type.size
            );
        } else {
            panic!("expected ColumnsAndConstraints");
        }
    } else {
        panic!("expected CreateTable, got {stmt:?}");
    }
}

#[test]
fn test_unary_plus() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT +42";
    let parse_result = crate::parse(sql).unwrap();
    let stmt = translator.translate(&parse_result).unwrap();
    assert!(matches!(stmt, ast::Stmt::Select(_)));
}

#[test]
fn test_unary_minus() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT -42";
    let parse_result = crate::parse(sql).unwrap();
    let stmt = translator.translate(&parse_result).unwrap();
    assert!(matches!(stmt, ast::Stmt::Select(_)));
}

#[test]
fn test_basic_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM users WHERE id = 1";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);

    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        // Check the select body
        if let ast::OneSelect::Select {
            columns,
            from,
            where_clause,
            ..
        } = &select.body.select
        {
            // Should have one result column (*)
            assert_eq!(columns.len(), 1);
            matches!(columns[0], ast::ResultColumn::Star);

            // Should have FROM clause
            assert!(from.is_some());

            // Should have WHERE clause
            assert!(where_clause.is_some());
        } else {
            panic!("Expected OneSelect::Select");
        }
    }
}

#[test]
fn test_table_name_mapping() {
    let translator = PostgreSQLTranslator::new();

    // Test pg_tables passes through as a virtual table (not mapped to sqlite_master)
    let sql = "SELECT * FROM pg_tables";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { from, .. } = &select.body.select {
            if let Some(from_clause) = from {
                if let ast::SelectTable::Table(qualified_name, _, _) = &*from_clause.select {
                    assert_eq!(qualified_name.name.as_str(), "pg_tables");
                } else {
                    panic!("Expected table reference");
                }
            } else {
                panic!("Expected FROM clause");
            }
        } else {
            panic!("Expected OneSelect::Select");
        }
    } else {
        panic!("Expected select query");
    }
}

#[test]
fn test_simple_select_star() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM sqlite_master";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);
    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        if let ast::OneSelect::Select { columns, from, .. } = &select.body.select {
            // Should have one result column: *
            assert_eq!(columns.len(), 1);
            assert!(
                matches!(columns[0], ast::ResultColumn::Star),
                "Expected ResultColumn::Star but got {:?}",
                columns[0]
            );

            // Should have FROM clause
            if let Some(from_clause) = from {
                if let ast::SelectTable::Table(qualified_name, alias, _) = &*from_clause.select {
                    assert_eq!(qualified_name.name.as_str(), "sqlite_master");
                    assert!(alias.is_none());
                } else {
                    panic!("Expected table reference");
                }
            } else {
                panic!("Expected FROM clause");
            }
        } else {
            panic!("Expected OneSelect::Select");
        }
    } else {
        panic!("Expected select query");
    }
}

#[test]
fn test_column_expressions() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT id, name FROM users";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);
    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        if let ast::OneSelect::Select { columns, from, .. } = &select.body.select {
            // Should have two result columns: id, name
            assert_eq!(columns.len(), 2);

            // First column should be 'id'
            if let ast::ResultColumn::Expr(expr, alias) = &columns[0] {
                assert!(
                    matches!(**expr, ast::Expr::Id(_)),
                    "Expected Name expression but got {expr:?}"
                );
                if let ast::Expr::Id(name) = &**expr {
                    assert_eq!(name.as_str(), "id");
                }
                assert!(alias.is_none());
            } else {
                panic!("Expected expression result column for first column");
            }

            // Second column should be 'name'
            if let ast::ResultColumn::Expr(expr, alias) = &columns[1] {
                assert!(
                    matches!(**expr, ast::Expr::Id(_)),
                    "Expected Name expression but got {expr:?}"
                );
                if let ast::Expr::Id(name) = &**expr {
                    assert_eq!(name.as_str(), "name");
                }
                assert!(alias.is_none());
            } else {
                panic!("Expected expression result column for second column");
            }

            // Should have FROM clause
            assert!(from.is_some());
        } else {
            panic!("Expected OneSelect::Select");
        }
    } else {
        panic!("Expected select query");
    }
}

#[test]
fn test_qualified_column_expressions() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT users.id, t.name FROM users t";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);
    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        if let ast::OneSelect::Select { columns, from, .. } = &select.body.select {
            // Should have two result columns: users.id, t.name
            assert_eq!(columns.len(), 2);

            // First column should be 'users.id'
            if let ast::ResultColumn::Expr(expr, alias) = &columns[0] {
                assert!(
                    matches!(**expr, ast::Expr::Qualified(_, _)),
                    "Expected Qualified expression but got {expr:?}"
                );
                if let ast::Expr::Qualified(table_name, col_name) = &**expr {
                    assert_eq!(table_name.as_str(), "users");
                    assert_eq!(col_name.as_str(), "id");
                }
                assert!(alias.is_none());
            } else {
                panic!("Expected expression result column for first qualified column");
            }

            // Second column should be 't.name'
            if let ast::ResultColumn::Expr(expr, alias) = &columns[1] {
                assert!(
                    matches!(**expr, ast::Expr::Qualified(_, _)),
                    "Expected Qualified expression but got {expr:?}"
                );
                if let ast::Expr::Qualified(table_name, col_name) = &**expr {
                    assert_eq!(table_name.as_str(), "t");
                    assert_eq!(col_name.as_str(), "name");
                }
                assert!(alias.is_none());
            } else {
                panic!("Expected expression result column for second qualified column");
            }

            // Should have FROM clause
            assert!(from.is_some());
        } else {
            panic!("Expected OneSelect::Select");
        }
    } else {
        panic!("Expected select query");
    }
}

#[test]
fn test_select_with_where_clause() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM users WHERE id = 1";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);
    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        if let ast::OneSelect::Select {
            columns,
            from,
            where_clause,
            ..
        } = &select.body.select
        {
            // Should have SELECT *
            assert_eq!(columns.len(), 1);
            assert!(matches!(columns[0], ast::ResultColumn::Star));

            // Should have FROM clause
            assert!(from.is_some());

            // Should have WHERE clause
            assert!(where_clause.is_some());
            if let Some(where_expr) = where_clause {
                // WHERE id = 1 should be a binary expression
                assert!(
                    matches!(**where_expr, ast::Expr::Binary(_, _, _)),
                    "Expected Binary expression but got {where_expr:?}"
                );
                if let ast::Expr::Binary(left, op, right) = &**where_expr {
                    // Left side should be column 'id'
                    assert!(
                        matches!(**left, ast::Expr::Id(_)),
                        "Expected Name expression for left side"
                    );
                    if let ast::Expr::Id(name) = &**left {
                        assert_eq!(name.as_str(), "id");
                    }

                    // Operator should be Equals
                    assert!(
                        matches!(op, ast::Operator::Equals),
                        "Expected Equals operator"
                    );

                    // Right side should be literal 1
                    assert!(
                        matches!(**right, ast::Expr::Literal(_)),
                        "Expected Literal expression for right side"
                    );
                    if let ast::Expr::Literal(literal) = &**right {
                        assert!(
                            matches!(literal, ast::Literal::Numeric(_)),
                            "Expected numeric literal"
                        );
                        if let ast::Literal::Numeric(num_str) = literal {
                            assert_eq!(num_str, "1");
                        }
                    }
                }
            }
        } else {
            panic!("Expected OneSelect::Select");
        }
    } else {
        panic!("Expected select query");
    }
}

#[test]
fn test_comprehensive_translation() {
    let translator = PostgreSQLTranslator::new();

    // Test various PostgreSQL to Turso AST translations
    let test_cases = vec![
        ("SELECT * FROM sqlite_master", "SELECT * with no WHERE"),
        (
            "SELECT name FROM pg_tables WHERE name = 'users'",
            "SELECT with WHERE and table mapping",
        ),
        (
            "SELECT id, name, age FROM users WHERE age > 18",
            "SELECT multiple columns with WHERE",
        ),
        ("SELECT 'hello', 42 FROM users", "SELECT with literals"),
    ];

    for (sql, description) in test_cases {
        println!("Testing: {description}");
        let parse_result = crate::parse(sql).unwrap();
        let translated = translator.translate(&parse_result);
        assert!(
            translated.is_ok(),
            "Failed to translate: {sql} ({description})"
        );

        if let Ok(ast::Stmt::Select(select)) = translated {
            // Verify it's a valid Select AST
            match &select.body.select {
                ast::OneSelect::Select { columns, .. } => {
                    assert!(!columns.is_empty(), "No columns in result for: {sql}");
                }
                _ => panic!("Expected OneSelect::Select for: {sql}"),
            }
        }
    }
}

#[test]
fn test_literal_expressions() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT 'hello', 42, 3.14 FROM users";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);
    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            assert_eq!(columns.len(), 3);

            // Check string literal (wrapped in single quotes for Turso AST convention)
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::Literal(ast::Literal::String(s)) = &**expr {
                    assert_eq!(s, "'hello'");
                } else {
                    panic!("Expected string literal");
                }
            } else {
                panic!("Expected expression result column");
            }

            // Check integer literal
            if let ast::ResultColumn::Expr(expr, _) = &columns[1] {
                if let ast::Expr::Literal(ast::Literal::Numeric(n)) = &**expr {
                    assert_eq!(n, "42");
                } else {
                    panic!("Expected numeric literal");
                }
            } else {
                panic!("Expected expression result column");
            }

            // A decimal literal is a numeric, as in PostgreSQL
            if let ast::ResultColumn::Expr(expr, _) = &columns[2] {
                if let ast::Expr::Cast { expr, type_name } = &**expr {
                    assert!(matches!(
                        &**expr,
                        ast::Expr::Literal(ast::Literal::String(s)) if s == "'3.14'"
                    ));
                    assert_eq!(type_name.as_ref().unwrap().name, "numeric");
                } else {
                    panic!("Expected a cast to numeric");
                }
            } else {
                panic!("Expected expression result column");
            }
        } else {
            panic!("Expected OneSelect::Select");
        }
    } else {
        panic!("Expected select query");
    }
}

#[test]
fn test_bool_expr_and_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM users WHERE age > 18 AND name = 'John'";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);
    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            assert!(where_clause.is_some());
            if let Some(where_expr) = where_clause {
                // Should be a binary AND expression
                assert!(
                    matches!(**where_expr, ast::Expr::Binary(_, ast::Operator::And, _)),
                    "Expected AND expression"
                );
            }
        }
    }
}

#[test]
fn test_bool_expr_or_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM users WHERE age > 18 OR name = 'John'";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);
    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            assert!(where_clause.is_some());
            if let Some(where_expr) = where_clause {
                // Should be a binary OR expression
                assert!(
                    matches!(**where_expr, ast::Expr::Binary(_, ast::Operator::Or, _)),
                    "Expected OR expression"
                );
            }
        }
    }
}

#[test]
fn test_in_list_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM users WHERE type IN ('admin', 'user', 'guest')";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);
    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            assert!(where_clause.is_some());
            if let Some(where_expr) = where_clause {
                // Should be an InList expression
                if let ast::Expr::InList { lhs, not, rhs } = &**where_expr {
                    assert!(!not, "Should not be NOT IN");
                    assert_eq!(rhs.len(), 3, "Should have 3 values in the IN list");

                    // Check that lhs is a column reference
                    assert!(
                        matches!(**lhs, ast::Expr::Id(_)),
                        "Left side should be a column name"
                    );

                    // Check that the list values are literals
                    for value in rhs {
                        assert!(
                            matches!(**value, ast::Expr::Literal(_)),
                            "IN list values should be literals"
                        );
                    }
                } else {
                    panic!("Expected InList expression but got: {where_expr:?}");
                }
            }
        }
    }
}

#[test]
fn test_like_translation() {
    let where_expr = where_clause_of("SELECT * FROM users WHERE name LIKE 'John%'");
    let ast::Expr::Like {
        lhs,
        not: false,
        op: ast::LikeOperator::Like,
        rhs,
        escape: None,
    } = &where_expr
    else {
        panic!("Expected LIKE expression but got: {where_expr:?}");
    };
    assert!(matches!(**lhs, ast::Expr::Id(_)));
    assert!(matches!(&**rhs, ast::Expr::Literal(ast::Literal::String(p)) if p == "'John%'"));
}

#[test]
fn test_not_like_translation() {
    let where_expr = where_clause_of("SELECT * FROM users WHERE name NOT LIKE 'sqlite\\_%'");
    let ast::Expr::Like {
        not: true,
        op: ast::LikeOperator::Like,
        rhs,
        ..
    } = &where_expr
    else {
        panic!("Expected NOT LIKE expression but got: {where_expr:?}");
    };
    assert!(matches!(&**rhs, ast::Expr::Literal(ast::Literal::String(p)) if p == "'sqlite\\_%'"));
}

#[test]
fn test_like_with_column_pattern_translation() {
    let where_expr = where_clause_of("SELECT * FROM users WHERE name NOT LIKE pattern");
    let ast::Expr::Like {
        not: true,
        op: ast::LikeOperator::Like,
        rhs,
        ..
    } = &where_expr
    else {
        panic!("Expected NOT LIKE expression but got: {where_expr:?}");
    };
    assert!(matches!(**rhs, ast::Expr::Id(_)));
}

fn without_parentheses(expr: &ast::Expr) -> &ast::Expr {
    match expr {
        ast::Expr::Parenthesized(inner) if inner.len() == 1 => without_parentheses(&inner[0]),
        other => other,
    }
}

fn index_where_clause_of(sql: &str) -> Result<ast::Expr, ParseError> {
    let translator = PostgreSQLTranslator::new();
    let parsed = crate::parse(sql).unwrap();
    let ast::Stmt::CreateIndex { where_clause, .. } = translator.translate(&parsed)? else {
        panic!("Expected CreateIndex statement");
    };
    Ok(*where_clause.expect("Expected a predicate"))
}

#[test]
fn test_like_in_an_index_is_the_node_of_a_query() {
    let in_index = index_where_clause_of(
        "CREATE INDEX i ON users (id) WHERE name LIKE 'John%' AND name NOT LIKE 'a\\_b'",
    )
    .unwrap();
    let in_query =
        where_clause_of("SELECT * FROM users WHERE name LIKE 'John%' AND name NOT LIKE 'a\\_b'");
    let (ast::Expr::Binary(left, ast::Operator::And, right), ast::Expr::Binary(q_left, _, q_right)) =
        (&in_index, &in_query)
    else {
        panic!("Expected AND but got: {in_index:?} and {in_query:?}");
    };
    assert!(matches!(
        without_parentheses(left),
        ast::Expr::Like {
            not: false,
            op: ast::LikeOperator::Like,
            ..
        }
    ));
    assert!(matches!(
        without_parentheses(right),
        ast::Expr::Like {
            not: true,
            op: ast::LikeOperator::Like,
            ..
        }
    ));
    assert_eq!(without_parentheses(left), without_parentheses(q_left));
    assert_eq!(without_parentheses(right), without_parentheses(q_right));
}

#[test]
fn test_like_in_an_index_takes_a_computed_pattern() {
    let where_expr =
        index_where_clause_of("CREATE INDEX i ON users (id) WHERE name LIKE 'a' || '%'").unwrap();
    assert!(matches!(
        without_parentheses(&where_expr),
        ast::Expr::Like {
            op: ast::LikeOperator::Like,
            ..
        }
    ));
}

#[test]
fn test_like_in_an_index_with_escape_is_refused() {
    let error =
        index_where_clause_of("CREATE INDEX i ON users (id) WHERE name LIKE 'a#_c' ESCAPE '#'")
            .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("CREATE INDEX does not support LIKE with ESCAPE"),
        "{error}"
    );
}

#[test]
fn test_ilike_translation_calls_the_operator() {
    let where_expr = where_clause_of("SELECT * FROM users WHERE name ILIKE 'John%'");
    assert!(
        matches!(&where_expr, ast::Expr::FunctionCall { name, args, .. } if name.as_str() == "~~*" && args.len() == 2),
        "Expected a call of ~~* but got: {where_expr:?}"
    );
}

#[test]
fn test_complex_schema_query_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT type, name FROM sqlite_schema WHERE type IN ('table', 'index', 'view') AND name NOT LIKE 'sqlite_%'";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result);
    assert!(translated.is_ok());

    if let Ok(ast::Stmt::Select(select)) = translated {
        if let ast::OneSelect::Select {
            columns,
            from,
            where_clause,
            ..
        } = &select.body.select
        {
            // Check columns
            assert_eq!(columns.len(), 2, "Should have 2 columns");

            // Check FROM clause
            assert!(from.is_some(), "Should have FROM clause");

            // Check WHERE clause structure
            assert!(where_clause.is_some(), "Should have WHERE clause");
            if let Some(where_expr) = where_clause {
                // Should be an AND expression
                if let ast::Expr::Binary(left, op, right) = &**where_expr {
                    assert!(matches!(op, ast::Operator::And), "Top level should be AND");

                    let (ast::Expr::Parenthesized(left), ast::Expr::Parenthesized(right)) =
                        (&**left, &**right)
                    else {
                        panic!("Both sides of AND should be parenthesized");
                    };

                    // Left side should be IN expression
                    assert!(
                        matches!(&left[..], [inner] if matches!(**inner, ast::Expr::InList { .. })),
                        "Left side should be IN list"
                    );

                    // Right side should be NOT LIKE expression
                    assert!(
                        matches!(&right[..], [inner] if matches!(**inner, ast::Expr::Like { not: true, .. })),
                        "Right side should be NOT LIKE"
                    );
                } else {
                    panic!("WHERE clause should be Binary expression");
                }
            }
        }
    } else {
        panic!("Translation should succeed");
    }
}

#[test]
fn test_group_by_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT age, COUNT(*) FROM users GROUP BY age";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { group_by, .. } = &select.body.select {
            let gb = group_by.as_ref().expect("Should have GROUP BY");
            assert_eq!(gb.exprs.len(), 1);
            assert!(gb.having.is_none());
        } else {
            panic!("Expected OneSelect::Select");
        }
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_group_by_having_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT age, COUNT(*) FROM users GROUP BY age HAVING COUNT(*) > 1";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { group_by, .. } = &select.body.select {
            let gb = group_by.as_ref().expect("Should have GROUP BY");
            assert_eq!(gb.exprs.len(), 1);
            assert!(gb.having.is_some(), "Should have HAVING clause");
        } else {
            panic!("Expected OneSelect::Select");
        }
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_distinct_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT DISTINCT name FROM users";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { distinctness, .. } = &select.body.select {
            assert!(
                matches!(distinctness, Some(ast::SelectDistinctness::Distinct)),
                "Should have DISTINCT"
            );
        } else {
            panic!("Expected OneSelect::Select");
        }
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_limit_offset_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM users LIMIT 10 OFFSET 5";
    let parse_result = crate::parse(sql).unwrap();
    let translated = translator.translate(&parse_result).unwrap();

    if let ast::Stmt::Select(select) = translated {
        let limit = select.limit.as_ref().expect("Should have LIMIT");
        assert!(limit.offset.is_some(), "Should have OFFSET");
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_begin_commit_rollback_translation() {
    let translator = PostgreSQLTranslator::new();

    let begin = crate::parse("BEGIN").unwrap();
    assert!(matches!(
        translator.translate(&begin).unwrap(),
        ast::Stmt::Begin {
            typ: Some(ast::TransactionType::Concurrent),
            ..
        }
    ));

    let commit = crate::parse("COMMIT").unwrap();
    assert!(matches!(
        translator.translate(&commit).unwrap(),
        ast::Stmt::Commit { .. }
    ));

    let rollback = crate::parse("ROLLBACK").unwrap();
    assert!(matches!(
        translator.translate(&rollback).unwrap(),
        ast::Stmt::Rollback { .. }
    ));
}

#[test]
fn test_drop_table_translation() {
    let translator = PostgreSQLTranslator::new();

    let sql = "DROP TABLE users";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    if let ast::Stmt::DropTable {
        if_exists,
        tbl_name,
    } = translated
    {
        assert!(!if_exists);
        assert_eq!(tbl_name.name.as_str(), "users");
    } else {
        panic!("Expected DropTable");
    }

    let sql = "DROP TABLE IF EXISTS users";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    if let ast::Stmt::DropTable { if_exists, .. } = translated {
        assert!(if_exists);
    } else {
        panic!("Expected DropTable");
    }
}

#[test]
fn test_insert_on_conflict_do_nothing() {
    let translator = PostgreSQLTranslator::new();
    let sql = "INSERT INTO users (id, name) VALUES (1, 'Alice') ON CONFLICT (id) DO NOTHING";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Insert { body, .. } = translated {
        if let ast::InsertBody::Select(_, upsert) = body {
            let upsert = upsert.expect("Should have ON CONFLICT");
            assert!(matches!(upsert.do_clause, ast::UpsertDo::Nothing));
            let index = upsert.index.as_ref().expect("Should have conflict target");
            assert_eq!(index.targets.len(), 1);
        } else {
            panic!("Expected InsertBody::Select");
        }
    } else {
        panic!("Expected Insert");
    }
}

#[test]
fn test_insert_on_conflict_do_update() {
    let translator = PostgreSQLTranslator::new();
    let sql = "INSERT INTO users (id, name) VALUES (1, 'Alice') ON CONFLICT (id) DO UPDATE SET name = 'Bob'";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Insert { body, .. } = translated {
        if let ast::InsertBody::Select(_, upsert) = body {
            let upsert = upsert.expect("Should have ON CONFLICT");
            if let ast::UpsertDo::Set { sets, .. } = &upsert.do_clause {
                assert_eq!(sets.len(), 1);
                assert_eq!(sets[0].col_names[0].as_str(), "name");
            } else {
                panic!("Expected UpsertDo::Set");
            }
        } else {
            panic!("Expected InsertBody::Select");
        }
    } else {
        panic!("Expected Insert");
    }
}

#[test]
fn test_insert_returning() {
    let translator = PostgreSQLTranslator::new();
    let sql = "INSERT INTO users (name) VALUES ('Alice') RETURNING id, name";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Insert { returning, .. } = translated {
        assert_eq!(returning.len(), 2);
    } else {
        panic!("Expected Insert");
    }
}

#[test]
fn test_update_returning() {
    let translator = PostgreSQLTranslator::new();
    let sql = "UPDATE users SET name = 'Bob' WHERE id = 1 RETURNING *";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Update(update) = translated {
        assert_eq!(update.returning.len(), 1);
        assert!(matches!(update.returning[0], ast::ResultColumn::Star));
    } else {
        panic!("Expected Update");
    }
}

#[test]
fn test_delete_returning() {
    let translator = PostgreSQLTranslator::new();
    let sql = "DELETE FROM users WHERE id = 1 RETURNING id, name";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Delete { returning, .. } = translated {
        assert_eq!(returning.len(), 2);
    } else {
        panic!("Expected Delete");
    }
}

#[test]
fn test_parameterized_insert() {
    let translator = PostgreSQLTranslator::new();
    let sql = "INSERT INTO users (id, name, age) VALUES ($1, $2, $3)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Insert {
        tbl_name,
        columns,
        body,
        ..
    } = translated
    {
        assert_eq!(tbl_name.name.as_str(), "users");
        assert_eq!(columns.len(), 3);
        // Verify the body has VALUES with $1, $2, $3 parameters
        if let ast::InsertBody::Select(select, _) = body {
            if let ast::OneSelect::Values(rows) = &select.body.select {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].len(), 3);
            } else {
                panic!("Expected Values");
            }
        } else {
            panic!("Expected Select body");
        }
    } else {
        panic!("Expected Insert");
    }
}

#[test]
fn test_parameterized_select() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM users WHERE age > $1 AND name = $2";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    // Should translate successfully without errors
    assert!(matches!(translated, ast::Stmt::Select(_)));
}

#[test]
fn test_parameterized_update() {
    let translator = PostgreSQLTranslator::new();
    let sql = "UPDATE users SET age = $1 WHERE id = $2";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    assert!(matches!(translated, ast::Stmt::Update { .. }));
}

#[test]
fn test_parameterized_delete() {
    let translator = PostgreSQLTranslator::new();
    let sql = "DELETE FROM users WHERE id = $1";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    assert!(matches!(translated, ast::Stmt::Delete { .. }));
}

#[test]
fn test_insert_with_default_values() {
    let translator = PostgreSQLTranslator::new();
    // Drizzle generates DEFAULT for columns with default values
    let sql = "INSERT INTO users (id, name, verified, jsonb) VALUES ($1, $2, default, default)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Insert { columns, body, .. } = translated {
        // DEFAULT columns should be stripped
        assert_eq!(columns.len(), 2, "should only have id and name columns");
        assert_eq!(columns[0].as_str(), "id");
        assert_eq!(columns[1].as_str(), "name");
        // VALUES should also have 2 entries per row
        if let ast::InsertBody::Select(select, _) = body {
            if let ast::OneSelect::Values(rows) = &select.body.select {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].len(), 2, "should only have 2 values per row");
            } else {
                panic!("Expected Values");
            }
        }
    } else {
        panic!("Expected Insert");
    }
}

#[test]
fn test_insert_multi_row_with_defaults() {
    let translator = PostgreSQLTranslator::new();
    let sql = "INSERT INTO t (a, b, c) VALUES ($1, default, $2), ($3, default, $4)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Insert { columns, body, .. } = translated {
        assert_eq!(columns.len(), 2, "column b should be stripped");
        assert_eq!(columns[0].as_str(), "a");
        assert_eq!(columns[1].as_str(), "c");
        if let ast::InsertBody::Select(select, _) = body {
            if let ast::OneSelect::Values(rows) = &select.body.select {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].len(), 2);
                assert_eq!(rows[1].len(), 2);
            } else {
                panic!("Expected Values");
            }
        }
    } else {
        panic!("Expected Insert");
    }
}

#[test]
fn test_cte_simple() {
    let translator = PostgreSQLTranslator::new();
    let sql = "WITH sq AS (SELECT 1 AS val) SELECT val FROM sq";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        assert!(select.with.is_some(), "WITH clause should be present");
        let with = select.with.unwrap();
        assert_eq!(with.ctes.len(), 1);
        assert_eq!(with.ctes[0].tbl_name.as_str(), "sq");
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_cte_multiple() {
    let translator = PostgreSQLTranslator::new();
    let sql = "WITH a AS (SELECT 1 AS x), b AS (SELECT 2 AS y) SELECT x, y FROM a, b";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        let with = select.with.unwrap();
        assert_eq!(with.ctes.len(), 2);
        assert_eq!(with.ctes[0].tbl_name.as_str(), "a");
        assert_eq!(with.ctes[1].tbl_name.as_str(), "b");
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_exists_subquery() {
    let translator = PostgreSQLTranslator::new();
    let sql = r#"SELECT name FROM users WHERE EXISTS (SELECT 1 FROM users WHERE name = 'Alice')"#;
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        let one_select = &select.body.select;
        if let ast::OneSelect::Select { where_clause, .. } = one_select {
            let where_expr = where_clause.as_ref().expect("Should have WHERE clause");
            assert!(
                matches!(where_expr.as_ref(), ast::Expr::Exists(_)),
                "Expected Exists expression"
            );
        } else {
            panic!("Expected Select variant");
        }
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_scalar_subquery() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT name FROM users WHERE salary > (SELECT AVG(salary) FROM users)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        let one_select = &select.body.select;
        if let ast::OneSelect::Select { where_clause, .. } = one_select {
            let where_expr = where_clause.as_ref().expect("Should have WHERE clause");
            // Should be BinaryOp(salary > Subquery(...))
            if let ast::Expr::Binary(_, op, rhs) = where_expr.as_ref() {
                assert_eq!(*op, ast::Operator::Greater);
                assert!(
                    matches!(rhs.as_ref(), ast::Expr::Subquery(_)),
                    "Expected Subquery expression on RHS"
                );
            } else {
                panic!("Expected Binary expression, got: {where_expr:?}");
            }
        } else {
            panic!("Expected Select variant");
        }
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_in_subquery() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT name FROM users WHERE id IN (SELECT user_id FROM orders)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        let one_select = &select.body.select;
        if let ast::OneSelect::Select { where_clause, .. } = one_select {
            let where_expr = where_clause.as_ref().expect("Should have WHERE clause");
            assert!(
                matches!(where_expr.as_ref(), ast::Expr::InSelect { not: false, .. }),
                "Expected InSelect expression"
            );
        } else {
            panic!("Expected Select variant");
        }
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_join_after_a_comma_keeps_its_order() {
    let translator = PostgreSQLTranslator::new();
    for (sql, expected) in [
        (
            "SELECT * FROM a, b JOIN c ON b.y < c.z",
            "SELECT * FROM a, b INNER JOIN c ON b.y < c.z",
        ),
        (
            "SELECT * FROM a, b CROSS JOIN c",
            "SELECT * FROM a, b INNER JOIN c",
        ),
        (
            "SELECT * FROM a, b CROSS JOIN LATERAL (SELECT a.x, b.y) s",
            "SELECT * FROM a, b INNER JOIN LATERAL (SELECT a.x, b.y) s",
        ),
    ] {
        let parsed = crate::parse(sql).unwrap();
        let translated = translator.translate(&parsed).unwrap();
        assert_eq!(translated.to_string(), expected);
    }
}

#[test]
fn test_lateral_subquery() {
    let translator = PostgreSQLTranslator::new();
    for (sql, expected) in [
        (
            "SELECT * FROM t1, LATERAL (SELECT t1.a) s",
            "SELECT * FROM t1, LATERAL (SELECT t1.a) s",
        ),
        (
            "SELECT * FROM t1 LEFT JOIN LATERAL (SELECT t1.a) s ON true",
            "SELECT * FROM t1 LEFT OUTER JOIN LATERAL (SELECT t1.a) s ON CAST (1 AS boolean)",
        ),
        (
            "SELECT * FROM t1, (SELECT 1) s",
            "SELECT * FROM t1, (SELECT 1) s",
        ),
    ] {
        let parsed = crate::parse(sql).unwrap();
        let translated = translator.translate(&parsed).unwrap();
        assert_eq!(translated.to_string(), expected);
    }
}

#[test]
fn test_right_or_full_join_after_a_comma_is_rejected() {
    let translator = PostgreSQLTranslator::new();
    for sql in [
        "SELECT * FROM a, b RIGHT JOIN c ON true",
        "SELECT * FROM a, b FULL JOIN c ON true",
        "SELECT * FROM a, b JOIN c ON true RIGHT JOIN d ON true",
    ] {
        let parsed = crate::parse(sql).unwrap();
        let err = translator.translate(&parsed).unwrap_err();
        assert_eq!(
            err.to_string(),
            "RIGHT and FULL joins after a comma in FROM are not supported",
            "{sql}"
        );
    }
}

#[test]
fn test_join_subquery() {
    let translator = PostgreSQLTranslator::new();
    let sql = r#"SELECT c.name, sq.cnt FROM cities c LEFT JOIN (SELECT city_id, count(*) as cnt FROM users GROUP BY city_id) sq ON c.id = sq.city_id"#;
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        let one_select = &select.body.select;
        if let ast::OneSelect::Select { from, .. } = one_select {
            let from_clause = from.as_ref().expect("Should have FROM clause");
            assert_eq!(from_clause.joins.len(), 1, "Should have one join");
            let join = &from_clause.joins[0];
            assert!(
                matches!(
                    join.table.as_ref(),
                    ast::SelectTable::Select { alias: Some(_), .. }
                ),
                "Join RHS should be a subquery with alias"
            );
        } else {
            panic!("Expected Select variant");
        }
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_offset_without_limit() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM users OFFSET 5";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        let lim = select
            .limit
            .as_ref()
            .expect("Should have limit (LIMIT -1 OFFSET 5)");
        // LIMIT should be -1 (unlimited)
        if let ast::Expr::Literal(ast::Literal::Numeric(n)) = lim.expr.as_ref() {
            assert_eq!(n, "-1");
        } else {
            panic!("Expected Numeric(-1) limit");
        }
        // OFFSET should be present
        assert!(lim.offset.is_some(), "Should have OFFSET");
    } else {
        panic!("Expected Select");
    }
}

#[test]
fn test_between_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM users WHERE age BETWEEN 18 AND 65";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            let w = where_clause.as_ref().expect("should have WHERE");
            assert!(
                matches!(&**w, ast::Expr::Between { not: false, .. }),
                "Expected BETWEEN expression, got: {w:?}"
            );
        } else {
            panic!("Expected Select variant");
        }
    }
}

#[test]
fn test_not_between_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM t WHERE x NOT BETWEEN 1 AND 10";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            let w = where_clause.as_ref().unwrap();
            assert!(matches!(&**w, ast::Expr::Between { not: true, .. }));
        }
    }
}

#[test]
fn test_is_distinct_from_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM t WHERE a IS DISTINCT FROM b";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            let w = where_clause.as_ref().unwrap();
            assert!(
                matches!(&**w, ast::Expr::Binary(_, ast::Operator::IsNot, _)),
                "IS DISTINCT FROM should map to IS NOT, got: {w:?}"
            );
        }
    }
}

#[test]
fn test_is_not_distinct_from_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM t WHERE a IS NOT DISTINCT FROM b";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            let w = where_clause.as_ref().unwrap();
            assert!(matches!(&**w, ast::Expr::Binary(_, ast::Operator::Is, _)));
        }
    }
}

#[test]
fn test_nullif_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT NULLIF(a, 0) FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            assert_eq!(columns.len(), 1);
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::FunctionCall { name, args, .. } = &**expr {
                    assert_eq!(name.as_str(), "NULLIF");
                    assert_eq!(args.len(), 2);
                } else {
                    panic!("Expected FunctionCall, got: {expr:?}");
                }
            }
        }
    }
}

#[test]
fn test_coalesce_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT COALESCE(a, b, 0) FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::FunctionCall { name, args, .. } = &**expr {
                    assert_eq!(name.as_str(), "COALESCE");
                    assert_eq!(args.len(), 3);
                } else {
                    panic!("Expected COALESCE function call");
                }
            }
        }
    }
}

#[test]
fn test_boolean_test_is_true() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM t WHERE active IS TRUE";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            let w = where_clause.as_ref().unwrap();
            assert!(
                matches!(&**w, ast::Expr::Binary(_, ast::Operator::Is, _)),
                "IS TRUE should map to IS TRUE, got: {w:?}"
            );
        }
    }
}

#[test]
fn test_boolean_test_is_false() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM t WHERE active IS FALSE";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            let w = where_clause.as_ref().unwrap();
            assert!(matches!(&**w, ast::Expr::Binary(_, ast::Operator::Is, _)));
        }
    }
}

#[test]
fn test_boolean_test_is_unknown() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT * FROM t WHERE x IS UNKNOWN";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            let w = where_clause.as_ref().unwrap();
            assert!(
                matches!(&**w, ast::Expr::IsNull(_)),
                "IS UNKNOWN should map to IS NULL"
            );
        }
    }
}

#[test]
fn test_drop_view_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "DROP VIEW IF EXISTS my_view";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    assert!(
        matches!(
            translated,
            ast::Stmt::DropView {
                if_exists: true,
                ..
            }
        ),
        "Expected DropView with IF EXISTS"
    );
}

#[test]
fn test_savepoint_translation() {
    let translator = PostgreSQLTranslator::new();

    let sql = "SAVEPOINT sp1";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    if let ast::Stmt::Savepoint { name } = &translated {
        assert_eq!(name.as_str(), "sp1");
    } else {
        panic!("Expected Savepoint, got: {translated:?}");
    }

    let sql = "RELEASE SAVEPOINT sp1";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    if let ast::Stmt::Release { name } = &translated {
        assert_eq!(name.as_str(), "sp1");
    } else {
        panic!("Expected Release, got: {translated:?}");
    }

    let sql = "ROLLBACK TO SAVEPOINT sp1";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    if let ast::Stmt::Rollback { savepoint_name, .. } = &translated {
        assert_eq!(savepoint_name.as_ref().unwrap().as_str(), "sp1");
    } else {
        panic!("Expected Rollback with savepoint, got: {translated:?}");
    }
}

#[test]
fn test_bitwise_operators() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT a & b, a | b, a << 2, a >> 1 FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            assert_eq!(columns.len(), 4);
            // a & b
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                assert!(matches!(
                    &**expr,
                    ast::Expr::Binary(_, ast::Operator::BitwiseAnd, _)
                ));
            }
            // a | b
            if let ast::ResultColumn::Expr(expr, _) = &columns[1] {
                assert!(matches!(
                    &**expr,
                    ast::Expr::Binary(_, ast::Operator::BitwiseOr, _)
                ));
            }
            // a << 2
            if let ast::ResultColumn::Expr(expr, _) = &columns[2] {
                assert!(matches!(
                    &**expr,
                    ast::Expr::Binary(_, ast::Operator::LeftShift, _)
                ));
            }
            // a >> 1
            if let ast::ResultColumn::Expr(expr, _) = &columns[3] {
                assert!(matches!(
                    &**expr,
                    ast::Expr::Binary(_, ast::Operator::RightShift, _)
                ));
            }
        }
    }
}

#[test]
fn test_current_timestamp_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT CURRENT_TIMESTAMP FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    let ast::Stmt::Select(selected) = translated else {
        panic!("Expected SELECT statement");
    };

    let ast::OneSelect::Select { columns, .. } = &selected.body.select else {
        panic!("Expected SELECT body");
    };

    let expected = [function_call("now", vec![])];

    assert_eq!(columns.len(), expected.len());

    for (col, expected_expr) in columns.iter().zip(&expected) {
        let ast::ResultColumn::Expr(expr, _) = col else {
            panic!("Expected column expression");
        };
        assert_eq!(expr.as_ref(), expected_expr);
    }
}

#[test]
fn test_greatest_least_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT GREATEST(a, b, c), LEAST(x, y) FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            assert_eq!(columns.len(), 2);
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::FunctionCall { name, args, .. } = &**expr {
                    assert_eq!(name.as_str(), crate::functions::GREATEST_FUNCTION);
                    assert_eq!(args.len(), 3);
                } else {
                    panic!("Expected the call of GREATEST");
                }
            }
            if let ast::ResultColumn::Expr(expr, _) = &columns[1] {
                if let ast::Expr::FunctionCall { name, args, .. } = &**expr {
                    assert_eq!(name.as_str(), crate::functions::LEAST_FUNCTION);
                    assert_eq!(args.len(), 2);
                } else {
                    panic!("Expected the call of LEAST");
                }
            }
        }
    }
}

#[test]
fn test_truncate_translation() {
    let translator = PostgreSQLTranslator::new();
    let sql = "TRUNCATE TABLE users";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Delete {
        tbl_name,
        where_clause,
        truncate,
        ..
    } = translated
    {
        assert_eq!(tbl_name.name.as_str(), "users");
        assert!(where_clause.is_none(), "TRUNCATE should have no WHERE");
        assert!(truncate, "TRUNCATE should need the TRUNCATE privilege");
    } else {
        panic!("Expected Delete for TRUNCATE, got: {translated:?}");
    }
}

#[test]
fn test_function_within_group_order_is_translated() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY x) FROM test";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    let ast::Stmt::Select(select) = translated else {
        panic!("expected select statement");
    };
    let ast::OneSelect::Select { columns, .. } = &select.body.select else {
        panic!("expected select body");
    };
    let ast::ResultColumn::Expr(expr, _) = &columns[0] else {
        panic!("expected result column");
    };
    let ast::Expr::FunctionCall {
        order_by,
        within_group,
        ..
    } = expr.as_ref()
    else {
        panic!("expected function call");
    };
    let [sorted_column] = within_group.as_slice() else {
        panic!("expected single sorted column");
    };
    let ast::Expr::Id(name) = sorted_column.expr.as_ref() else {
        panic!("expected id");
    };

    assert_eq!(name.as_str(), "x");
    assert!(order_by.is_empty());
}

#[test]
fn test_function_argument_order_is_translated() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT array_agg(x ORDER BY y) FROM test";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    let ast::Stmt::Select(select) = translated else {
        panic!("expected select statement");
    };
    let ast::OneSelect::Select { columns, .. } = &select.body.select else {
        panic!("expected select body");
    };
    let ast::ResultColumn::Expr(expr, _) = &columns[0] else {
        panic!("expected result column");
    };
    let ast::Expr::FunctionCall {
        order_by,
        within_group,
        ..
    } = expr.as_ref()
    else {
        panic!("expected function call");
    };
    let [sorted_column] = order_by.as_slice() else {
        panic!("expected single sorted column");
    };
    let ast::Expr::Id(name) = sorted_column.expr.as_ref() else {
        panic!("expected id");
    };

    assert_eq!(name.as_str(), "y");
    assert!(within_group.is_empty());
}

#[test]
fn test_function_passthrough_string_agg() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT string_agg(name, ', ') FROM users";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::FunctionCall { name, .. } = &**expr {
                    assert_eq!(
                        name.as_str(),
                        "string_agg",
                        "string_agg should pass through (resolved in core/function.rs)"
                    );
                } else {
                    panic!("Expected FunctionCall");
                }
            }
        }
    }
}

#[test]
fn test_function_passthrough_concat() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT concat(a, b, c) FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::FunctionCall { name, args, .. } = &**expr {
                    assert_eq!(
                        name.as_str(),
                        "concat",
                        "concat should pass through (resolved in core/function.rs)"
                    );
                    assert_eq!(args.len(), 3);
                } else {
                    panic!("Expected FunctionCall, got: {expr:?}");
                }
            }
        }
    }
}

#[test]
fn test_function_passthrough_now() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT now()";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::FunctionCall { name, .. } = &**expr {
                    assert_eq!(
                        name.as_str(),
                        "now",
                        "now() should pass through as registered scalar"
                    );
                } else {
                    panic!("Expected FunctionCall");
                }
            }
        }
    }
}

#[test]
fn test_function_passthrough_char_length() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT char_length(name) FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::FunctionCall { name, .. } = &**expr {
                    assert_eq!(
                        name.as_str(),
                        "char_length",
                        "char_length should pass through (resolved in core/function.rs)"
                    );
                }
            }
        }
    }
}

#[test]
fn test_function_passthrough_gen_random_uuid() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT gen_random_uuid()";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::FunctionCall { name, .. } = &**expr {
                    // gen_random_uuid is registered as a scalar function,
                    // not remapped at the AST level.
                    assert_eq!(name.as_str(), "gen_random_uuid");
                }
            }
        }
    }
}

#[test]
fn test_alter_table_alter_column_type() {
    assert_not_supported(
        "ALTER TABLE users ALTER COLUMN age TYPE bigint",
        "ALTER COLUMN ... TYPE",
    );
}

#[test]
fn test_alter_table_set_not_null_unsupported() {
    let translator = PostgreSQLTranslator::new();
    let sql = "ALTER TABLE users ALTER COLUMN name SET NOT NULL";
    let parsed = crate::parse(sql).unwrap();
    let err = translator.translate(&parsed).unwrap_err();
    assert!(
        err.to_string().contains("not supported"),
        "expected unsupported error, got: {err}"
    );
}

#[test]
fn test_alter_table_set_default_unsupported() {
    let translator = PostgreSQLTranslator::new();
    let sql = "ALTER TABLE users ALTER COLUMN created_at SET DEFAULT now()";
    let parsed = crate::parse(sql).unwrap();
    let err = translator.translate(&parsed).unwrap_err();
    assert!(
        err.to_string().contains("not supported"),
        "expected unsupported error, got: {err}"
    );
}

#[test]
fn test_array_contains_operator() {
    let wc = where_clause_of("SELECT id FROM posts WHERE tags @> '{\"ORM\"}'");
    let ast::Expr::Binary(lhs, ast::Operator::ArrayContains, rhs) = wc else {
        panic!("Expected ArrayContains for @>, got: {wc:?}");
    };
    assert!(
        matches!(&*lhs, ast::Expr::Id(name) if name.as_str() == "tags"),
        "{lhs:?}"
    );
    assert!(matches!(&*rhs, ast::Expr::Literal(_)), "{rhs:?}");
}

/// `a <@ b` is `b @> a`.
#[test]
fn test_array_contained_operator() {
    let wc = where_clause_of("SELECT id FROM posts WHERE tags <@ '{\"ORM\"}'");
    let ast::Expr::Binary(lhs, ast::Operator::ArrayContains, rhs) = wc else {
        panic!("Expected ArrayContains for <@, got: {wc:?}");
    };
    assert!(matches!(&*lhs, ast::Expr::Literal(_)), "{lhs:?}");
    assert!(
        matches!(&*rhs, ast::Expr::Id(name) if name.as_str() == "tags"),
        "{rhs:?}"
    );
}

/// Extract the WHERE clause of a translated single SELECT.
fn where_clause_of(sql: &str) -> ast::Expr {
    let translator = PostgreSQLTranslator::new();
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    let ast::Stmt::Select(select) = translated else {
        panic!("Expected Select statement");
    };
    let ast::OneSelect::Select { where_clause, .. } = &select.body.select else {
        panic!("Expected Select variant");
    };
    *where_clause
        .as_ref()
        .expect("Expected WHERE clause")
        .clone()
}

#[test]
fn test_eq_any_array_literal_becomes_in_list() {
    let wc = where_clause_of("SELECT id FROM t WHERE id = ANY(ARRAY[1, 2, 3])");
    let ast::Expr::InList { not, rhs, .. } = wc else {
        panic!("Expected InList for = ANY(array literal), got: {wc:?}");
    };
    assert!(!not);
    assert_eq!(rhs.len(), 3);
}

#[test]
fn test_eq_any_param_becomes_array_contains() {
    let wc = where_clause_of("SELECT id FROM t WHERE id = ANY($1)");
    let ast::Expr::FunctionCall { name, args, .. } = wc else {
        panic!("Expected FunctionCall for = ANY(param), got: {wc:?}");
    };
    assert_eq!(name.as_str(), "array_contains");
    assert_eq!(args.len(), 2);
    assert!(
        matches!(&*args[0], ast::Expr::Parameter(_)),
        "array argument must come first, got: {:?}",
        args[0]
    );
}

#[test]
fn test_ne_all_array_literal_becomes_not_in_list() {
    let wc = where_clause_of("SELECT id FROM t WHERE id <> ALL(ARRAY[1, 2])");
    let ast::Expr::InList { not, rhs, .. } = wc else {
        panic!("Expected InList for != ALL(array literal), got: {wc:?}");
    };
    assert!(not);
    assert_eq!(rhs.len(), 2);
}

#[test]
fn test_ne_all_param_becomes_not_array_contains() {
    let wc = where_clause_of("SELECT id FROM t WHERE id != ALL($1)");
    let ast::Expr::Unary(ast::UnaryOperator::Not, inner) = wc else {
        panic!("Expected NOT(...) for != ALL(param), got: {wc:?}");
    };
    let ast::Expr::FunctionCall { name, .. } = &*inner else {
        panic!("Expected FunctionCall under NOT, got: {inner:?}");
    };
    assert_eq!(name.as_str(), "array_contains");
}

#[test]
fn test_unsupported_any_all_operators_error() {
    let translator = PostgreSQLTranslator::new();
    for sql in [
        "SELECT 1 WHERE 2 > ANY(ARRAY[1, 5])",
        "SELECT 1 WHERE 2 <> ANY(ARRAY[1, 5])",
        "SELECT 1 WHERE 2 = ALL(ARRAY[2, 2])",
    ] {
        let parsed = crate::parse(sql).unwrap();
        let err = translator.translate(&parsed).unwrap_err();
        assert!(
            err.to_string().contains("not supported"),
            "expected loud error for {sql}, got: {err}"
        );
    }
}

#[test]
fn test_simple_explain_translates_to_query_plan() {
    let translator = PostgreSQLTranslator::new();
    let parsed = crate::parse("EXPLAIN SELECT 1").unwrap();
    let translated = translator.translate_with_prereqs(&parsed).unwrap();
    assert!(translated.prereqs.is_empty());
    assert!(matches!(translated.cmd, ast::Cmd::ExplainQueryPlan { .. }));
}

#[test]
fn test_explain_options_error() {
    let translator = PostgreSQLTranslator::new();
    for sql in [
        "EXPLAIN ANALYZE SELECT 1",
        "EXPLAIN (VERBOSE) SELECT 1",
        "EXPLAIN (COSTS OFF) SELECT 1",
    ] {
        let parsed = crate::parse(sql).unwrap();
        let err = translator.translate_with_prereqs(&parsed).unwrap_err();
        assert!(
            err.to_string().contains("EXPLAIN options"),
            "expected EXPLAIN option error for {sql}, got: {err}"
        );
    }
}

#[cfg(not(feature = "pg_parser"))]
#[test]
fn test_explain_missing_statement_error() {
    let translator = PostgreSQLTranslator::new();
    for query in [
        None,
        Some(Box::new(pg_query::protobuf::Node { node: None })),
    ] {
        let explain = pg_query::protobuf::ExplainStmt {
            query,
            options: vec![],
        };
        let err = translator.translate_explain(&explain).unwrap_err();
        assert!(
            err.to_string().contains("EXPLAIN missing statement"),
            "expected missing statement error, got: {err}"
        );
    }
}

// The parser never gives an EXPLAIN without its statement, so the tree is
// built by hand. pg_ast has no node without a variant, the protobuf
// `Node { node: None }` that the test above also tries.
#[cfg(feature = "pg_parser")]
#[test]
fn test_explain_missing_statement_error() {
    let translator = PostgreSQLTranslator::new();
    let mut tree = pg_ast::Ast::new("");
    let explain = tree.alloc(pg_ast::ExplainStmt::default());
    let explain = pg_ast::view::View::new(&tree, explain).unwrap();
    let err = translator.translate_explain(explain).unwrap_err();
    assert!(
        err.to_string().contains("EXPLAIN missing statement"),
        "expected missing statement error, got: {err}"
    );
}

#[test]
fn test_array_overlaps_operator() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT id FROM posts WHERE tags && '{\"ORM\"}'";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { where_clause, .. } = &select.body.select {
            let wc = where_clause.as_ref().expect("Expected WHERE clause");
            assert!(
                matches!(&**wc, ast::Expr::Binary(_, ast::Operator::ArrayOverlap, _)),
                "Expected the operator for &&, got: {wc:?}"
            );
        } else {
            panic!("Expected Select variant");
        }
    } else {
        panic!("Expected Select statement");
    }
}

#[test]
fn test_array_constructor() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT ARRAY['a', 'b', 'c']";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            let col = &columns[0];
            if let ast::ResultColumn::Expr(expr, _) = col {
                if let ast::Expr::FunctionCall { name, args, .. } = &**expr {
                    assert_eq!(name.as_str(), "array");
                    assert_eq!(args.len(), 3);
                } else {
                    panic!("Expected FunctionCall for ARRAY[...], got: {expr:?}");
                }
            } else {
                panic!("Expected Expr column");
            }
        } else {
            panic!("Expected Select variant");
        }
    } else {
        panic!("Expected Select statement");
    }
}

#[test]
fn test_array_subscript() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT tags[1] FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            let col = &columns[0];
            if let ast::ResultColumn::Expr(expr, _) = col {
                if let ast::Expr::FunctionCall { name, args, .. } = &**expr {
                    assert_eq!(name.as_str(), "array_element");
                    assert_eq!(args.len(), 2);
                } else {
                    panic!("Expected FunctionCall for tags[1], got: {expr:?}");
                }
            } else {
                panic!("Expected Expr column");
            }
        } else {
            panic!("Expected Select variant");
        }
    } else {
        panic!("Expected Select statement");
    }
}

#[test]
fn test_array_slice() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT tags[1:3] FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();
    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { columns, .. } = &select.body.select {
            let col = &columns[0];
            if let ast::ResultColumn::Expr(expr, _) = col {
                if let ast::Expr::FunctionCall { name, args, .. } = &**expr {
                    assert_eq!(name.as_str(), "array_slice");
                    assert_eq!(args.len(), 3);
                } else {
                    panic!("Expected FunctionCall for tags[1:3], got: {expr:?}");
                }
            } else {
                panic!("Expected Expr column");
            }
        } else {
            panic!("Expected Select variant");
        }
    } else {
        panic!("Expected Select statement");
    }
}

#[test]
fn a_subscript_of_more_than_six_dimensions_is_refused() {
    let subscripts = |count: usize, slice: bool| {
        let one = if slice { "[1:1]" } else { "[1]" };
        format!("SELECT a{} FROM t", one.repeat(count))
    };
    for slice in [false, true] {
        assert_translates(&subscripts(6, slice));
        for count in [7, 8] {
            assert_rejected(
                &subscripts(count, slice),
                &format!("number of array dimensions ({count}) exceeds the maximum allowed (6)"),
            );
        }
    }
    assert_rejected(
        "SELECT a[1][1:2][1][1][1][1][1] FROM t",
        "number of array dimensions (7)",
    );
}

#[test]
fn test_create_materialized_view() {
    let translator = PostgreSQLTranslator::new();
    let sql = "CREATE MATERIALIZED VIEW totals AS SELECT category, SUM(price) FROM products GROUP BY category";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    match translated {
        ast::Stmt::CreateMaterializedView {
            if_not_exists,
            view_name,
            ..
        } => {
            assert!(!if_not_exists);
            assert_eq!(view_name.name.as_str(), "totals");
        }
        other => panic!("Expected CreateMaterializedView, got: {other:?}"),
    }
}

#[test]
fn test_create_materialized_view_if_not_exists() {
    let translator = PostgreSQLTranslator::new();
    let sql = "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT 1";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    match translated {
        ast::Stmt::CreateMaterializedView { if_not_exists, .. } => {
            assert!(if_not_exists);
        }
        other => panic!("Expected CreateMaterializedView, got: {other:?}"),
    }
}

#[test]
fn test_drop_materialized_view() {
    let translator = PostgreSQLTranslator::new();
    let sql = "DROP MATERIALIZED VIEW my_view";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    match translated {
        ast::Stmt::DropView {
            if_exists,
            view_name,
        } => {
            assert!(!if_exists);
            assert_eq!(view_name.name.as_str(), "my_view");
        }
        other => panic!("Expected DropView, got: {other:?}"),
    }
}

#[test]
fn test_refresh_materialized_view() {
    let sql = "REFRESH MATERIALIZED VIEW my_view";
    let parsed = crate::parse(sql).unwrap();
    // REFRESH is intercepted in pg_dispatch, but the translator should not error
    // if it encounters it — it falls to the catch-all arm.
    // For this test, just verify parsing succeeds.
    #[cfg(not(feature = "pg_parser"))]
    assert!(!parsed.protobuf.nodes().is_empty());
    #[cfg(feature = "pg_parser")]
    assert!(crate::first_statement(&parsed).is_some());
}

// -----------------------------------------------------------------------
// Named windows
// -----------------------------------------------------------------------

#[test]
fn test_named_window_basic() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT SUM(x) OVER w FROM t WINDOW w AS (PARTITION BY y)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select {
            window_clause,
            columns,
            ..
        } = &select.body.select
        {
            // WINDOW clause should have one definition
            assert_eq!(window_clause.len(), 1);
            assert_eq!(window_clause[0].name.as_str(), "w");
            assert_eq!(window_clause[0].window.partition_by.len(), 1);
            assert!(window_clause[0].window.order_by.is_empty());

            // The function should reference the named window
            if let ast::ResultColumn::Expr(expr, _) = &columns[0] {
                if let ast::Expr::FunctionCall { filter_over, .. } = &**expr {
                    assert!(
                        matches!(filter_over.over_clause.as_deref(), Some(ast::Over::Name(n)) if n.as_str() == "w"),
                        "Expected Over::Name(\"w\"), got: {:?}",
                        filter_over.over_clause
                    );
                } else {
                    panic!("Expected FunctionCall");
                }
            }
        } else {
            panic!("Expected Select");
        }
    } else {
        panic!("Expected Select statement");
    }
}

#[test]
fn test_create_index_nulls_ordering() {
    let translator = PostgreSQLTranslator::new();

    let cases = [
        ("CREATE INDEX i ON t (a)", Some(ast::NullsOrder::Last)),
        (
            "CREATE INDEX i ON t (a NULLS FIRST)",
            Some(ast::NullsOrder::First),
        ),
        (
            "CREATE INDEX i ON t (a NULLS LAST)",
            Some(ast::NullsOrder::Last),
        ),
        ("CREATE INDEX i ON t (a ASC)", Some(ast::NullsOrder::Last)),
        (
            "CREATE INDEX i ON t (a ASC NULLS FIRST)",
            Some(ast::NullsOrder::First),
        ),
        (
            "CREATE INDEX i ON t (a ASC NULLS LAST)",
            Some(ast::NullsOrder::Last),
        ),
        ("CREATE INDEX i ON t (a DESC)", Some(ast::NullsOrder::First)),
        (
            "CREATE INDEX i ON t (a DESC NULLS FIRST)",
            Some(ast::NullsOrder::First),
        ),
        (
            "CREATE INDEX i ON t (a DESC NULLS LAST)",
            Some(ast::NullsOrder::Last),
        ),
    ];

    for (sql, expected_nulls) in cases {
        let parsed = crate::parse(sql).unwrap();
        let translated = translator.translate(&parsed).unwrap();
        let ast::Stmt::CreateIndex { columns, .. } = translated else {
            panic!("expected CREATE INDEX statement for {sql}");
        };
        assert_eq!(columns.len(), 1, "for {sql}");
        assert_eq!(columns[0].nulls, expected_nulls, "for {sql}");
    }
}

#[test]
fn test_order_by_nulls_ordering() {
    let translator = PostgreSQLTranslator::new();

    let cases = [
        ("SELECT * FROM t ORDER BY a", Some(ast::NullsOrder::Last)),
        (
            "SELECT * FROM t ORDER BY a ASC",
            Some(ast::NullsOrder::Last),
        ),
        (
            "SELECT * FROM t ORDER BY a DESC",
            Some(ast::NullsOrder::First),
        ),
        (
            "SELECT * FROM t ORDER BY a NULLS FIRST",
            Some(ast::NullsOrder::First),
        ),
        (
            "SELECT * FROM t ORDER BY a NULLS LAST",
            Some(ast::NullsOrder::Last),
        ),
        (
            "SELECT * FROM t ORDER BY a DESC NULLS FIRST",
            Some(ast::NullsOrder::First),
        ),
        (
            "SELECT * FROM t ORDER BY a ASC NULLS LAST",
            Some(ast::NullsOrder::Last),
        ),
    ];

    for (sql, expected_nulls) in cases {
        let parsed = crate::parse(sql).unwrap();
        let translated = translator.translate(&parsed).unwrap();
        let ast::Stmt::Select(select) = translated else {
            panic!("expected Select statement for {sql}");
        };
        assert_eq!(select.order_by.len(), 1, "for {sql}");
        assert_eq!(select.order_by[0].nulls, expected_nulls, "for {sql}");
    }
}

#[test]
fn test_compound_select_order_by_nulls_ordering() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT a FROM t1 UNION SELECT a FROM t2 ORDER BY a NULLS LAST";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    let ast::Stmt::Select(select) = translated else {
        panic!("expected Select statement");
    };
    assert_eq!(select.body.compounds.len(), 1, "expected one UNION arm");
    assert_eq!(select.order_by.len(), 1);
    assert_eq!(select.order_by[0].nulls, Some(ast::NullsOrder::Last));
}

#[test]
fn test_values_order_by_nulls_ordering() {
    let translator = PostgreSQLTranslator::new();
    let sql = "VALUES (1), (NULL), (2) ORDER BY 1 NULLS LAST";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    let ast::Stmt::Select(select) = translated else {
        panic!("expected Select statement");
    };
    assert!(
        matches!(select.body.select, ast::OneSelect::Values(_)),
        "expected a VALUES body, got {:?}",
        select.body.select
    );
    assert_eq!(select.order_by.len(), 1);
    assert_eq!(select.order_by[0].nulls, Some(ast::NullsOrder::Last));
}

#[test]
fn test_window_order_by_nulls_ordering() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT ROW_NUMBER() OVER (ORDER BY salary NULLS LAST) FROM t";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    let ast::Stmt::Select(select) = translated else {
        panic!("expected Select statement");
    };
    let ast::OneSelect::Select { columns, .. } = &select.body.select else {
        panic!("expected Select body");
    };
    let ast::ResultColumn::Expr(expr, _) = &columns[0] else {
        panic!("expected expression result column");
    };
    let ast::Expr::FunctionCall { filter_over, .. } = expr.as_ref() else {
        panic!("expected function call expression, got {expr:?}");
    };
    let Some(ast::Over::Window(window)) = filter_over.over_clause.as_deref() else {
        panic!(
            "expected inline OVER window, got {:?}",
            filter_over.over_clause
        );
    };
    assert_eq!(window.order_by.len(), 1);
    assert_eq!(window.order_by[0].nulls, Some(ast::NullsOrder::Last));
}

#[test]
fn test_named_window_with_order_by() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT ROW_NUMBER() OVER w FROM t WINDOW w AS (PARTITION BY dept ORDER BY salary)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { window_clause, .. } = &select.body.select {
            assert_eq!(window_clause.len(), 1);
            assert_eq!(window_clause[0].name.as_str(), "w");
            assert_eq!(window_clause[0].window.partition_by.len(), 1);
            assert_eq!(window_clause[0].window.order_by.len(), 1);
        }
    }
}

#[test]
fn test_multiple_named_windows() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT SUM(x) OVER w1, AVG(x) OVER w2 FROM t \
                   WINDOW w1 AS (PARTITION BY a), w2 AS (ORDER BY b)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { window_clause, .. } = &select.body.select {
            assert_eq!(window_clause.len(), 2);
            assert_eq!(window_clause[0].name.as_str(), "w1");
            assert_eq!(window_clause[0].window.partition_by.len(), 1);
            assert!(window_clause[0].window.order_by.is_empty());
            assert_eq!(window_clause[1].name.as_str(), "w2");
            assert!(window_clause[1].window.partition_by.is_empty());
            assert_eq!(window_clause[1].window.order_by.len(), 1);
        }
    }
}

#[test]
fn test_named_window_with_frame() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT SUM(x) OVER w FROM t \
                   WINDOW w AS (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { window_clause, .. } = &select.body.select {
            assert_eq!(window_clause.len(), 1);
            assert!(window_clause[0].window.frame_clause.is_some());
            let frame = window_clause[0].window.frame_clause.as_ref().unwrap();
            assert_eq!(frame.mode, ast::FrameMode::Rows);
        }
    }
}

#[test]
fn test_named_window_inheritance() {
    let translator = PostgreSQLTranslator::new();
    // w2 inherits from w1 and adds ORDER BY
    let sql = "SELECT SUM(x) OVER w2 FROM t \
                   WINDOW w1 AS (PARTITION BY dept), w2 AS (w1 ORDER BY salary)";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { window_clause, .. } = &select.body.select {
            assert_eq!(window_clause.len(), 2);
            // w1 has no base
            assert!(window_clause[0].window.base.is_none());
            // w2 inherits from w1
            assert_eq!(
                window_clause[1].window.base.as_ref().map(|n| n.as_str()),
                Some("w1")
            );
            assert_eq!(window_clause[1].window.order_by.len(), 1);
        }
    }
}

#[test]
fn test_named_window_empty_over() {
    let translator = PostgreSQLTranslator::new();
    let sql = "SELECT COUNT(*) OVER w FROM t WINDOW w AS ()";
    let parsed = crate::parse(sql).unwrap();
    let translated = translator.translate(&parsed).unwrap();

    if let ast::Stmt::Select(select) = translated {
        if let ast::OneSelect::Select { window_clause, .. } = &select.body.select {
            assert_eq!(window_clause.len(), 1);
            assert_eq!(window_clause[0].name.as_str(), "w");
            assert!(window_clause[0].window.partition_by.is_empty());
            assert!(window_clause[0].window.order_by.is_empty());
            assert!(window_clause[0].window.frame_clause.is_none());
        }
    }
}

// -----------------------------------------------------------------------
// COPY statement translation
// -----------------------------------------------------------------------

#[test]
fn test_copy_translation_is_rejected() {
    let translator = PostgreSQLTranslator::new();
    let sql = "COPY users FROM '/path/to/file.tsv'";
    let parsed = crate::parse(sql).unwrap();
    let err = translator.translate(&parsed).unwrap_err();
    assert!(err
        .to_string()
        .contains("COPY is handled at the postgres frontend layer"));
}

#[test]
fn fail_closed_schema_statements() {
    for (sql, needle) in [
        ("CREATE SCHEMA AUTHORIZATION bob", "AUTHORIZATION"),
        ("CREATE SCHEMA s AUTHORIZATION bob", "AUTHORIZATION"),
    ] {
        let parsed = crate::parse(sql).unwrap();
        let err = try_extract_create_schema(&parsed)
            .expect_err(sql)
            .to_string();
        assert!(
            err.contains("not supported") && err.contains(needle),
            "{sql}: {err}"
        );
    }
    let parsed = crate::parse("DROP SCHEMA a, b").unwrap();
    assert!(try_extract_drop_schema(&parsed).is_none());
    assert_not_supported("DROP SCHEMA a, b", "several objects");
    let parsed = crate::parse("CREATE SCHEMA IF NOT EXISTS s").unwrap();
    assert!(try_extract_create_schema(&parsed).unwrap().is_some());
}

#[test]
fn fail_closed_refresh_with_no_data() {
    let parsed = crate::parse("REFRESH MATERIALIZED VIEW m WITH NO DATA").unwrap();
    let err = try_extract_refresh_matview(&parsed)
        .unwrap_err()
        .to_string();
    assert!(err.contains("WITH NO DATA"), "{err}");
    for sql in [
        "REFRESH MATERIALIZED VIEW m",
        "REFRESH MATERIALIZED VIEW CONCURRENTLY m WITH DATA",
    ] {
        let stmt = try_extract_refresh_matview(&crate::parse(sql).unwrap()).unwrap();
        assert_eq!(stmt.map(|stmt| stmt.name).as_deref(), Some("m"), "{sql}");
    }
}

#[test]
fn comment_on_names_its_object_and_its_comment() {
    let stmt = |sql: &str| try_extract_comment_on(&crate::parse(sql).unwrap()).unwrap();
    let relation = |kind, schema: Option<&str>, name: &str| PgCommentObject::Relation {
        kind,
        schema: schema.map(str::to_string),
        name: name.to_string(),
    };
    for (sql, object) in [
        (
            "COMMENT ON TABLE s.t IS 'x'",
            relation(ast::RelationKind::Table, Some("s"), "t"),
        ),
        (
            "COMMENT ON VIEW v IS 'x'",
            relation(ast::RelationKind::View, None, "v"),
        ),
        (
            "COMMENT ON MATERIALIZED VIEW mv IS 'x'",
            relation(ast::RelationKind::MaterializedView, None, "mv"),
        ),
        (
            "COMMENT ON INDEX i IS 'x'",
            relation(ast::RelationKind::Index, None, "i"),
        ),
        (
            "COMMENT ON SEQUENCE s IS 'x'",
            relation(ast::RelationKind::Sequence, None, "s"),
        ),
        (
            "COMMENT ON COLUMN s.t.a IS 'x'",
            PgCommentObject::Column {
                schema: Some("s".to_string()),
                table: "t".to_string(),
                column: "a".to_string(),
            },
        ),
        (
            "COMMENT ON SCHEMA sc IS 'x'",
            PgCommentObject::Schema("sc".to_string()),
        ),
        (
            "COMMENT ON CONSTRAINT c ON t IS 'x'",
            PgCommentObject::Unsupported("CONSTRAINT"),
        ),
        (
            "COMMENT ON TYPE ty IS 'x'",
            PgCommentObject::Unsupported("TYPE"),
        ),
        (
            "COMMENT ON FUNCTION s.f(int) IS 'x'",
            PgCommentObject::Function(PgFunctionTarget {
                schema: Some("s".to_string()),
                name: "f".to_string(),
                argument_types: Some(vec!["int4".to_string()]),
            }),
        ),
        (
            "COMMENT ON FUNCTION f IS 'x'",
            PgCommentObject::Function(PgFunctionTarget {
                schema: None,
                name: "f".to_string(),
                argument_types: None,
            }),
        ),
        (
            "COMMENT ON ROLE r IS 'x'",
            PgCommentObject::Unsupported("ROLE"),
        ),
        (
            "COMMENT ON LANGUAGE sql IS 'x'",
            PgCommentObject::Unsupported("this kind of object"),
        ),
    ] {
        assert_eq!(stmt(sql).object, object, "{sql}");
        assert_eq!(stmt(sql).comment.as_deref(), Some("x"), "{sql}");
    }
    for sql in ["COMMENT ON TABLE t IS NULL", "COMMENT ON TABLE t IS ''"] {
        assert_eq!(stmt(sql).comment, None, "{sql}");
    }
}

#[test]
fn test_try_extract_copy_from() {
    let parsed = crate::parse("COPY users FROM '/tmp/data.tsv'").unwrap();
    let copy = try_extract_copy_from(&parsed).unwrap().unwrap();
    assert_eq!(copy.table_name, "users");
    assert!(copy.schema_name.is_none());
    assert!(copy.columns.is_none());
    assert_eq!(copy.filename, "/tmp/data.tsv");
    assert!(!copy.header);
    assert!(copy.delimiter.is_none());
    assert!(copy.null_string.is_none());
}

#[test]
fn test_try_extract_copy_from_not_to() {
    let parsed = crate::parse("COPY users TO '/tmp/out.tsv'").unwrap();
    assert!(try_extract_copy_from(&parsed).unwrap().is_none());
}

#[test]
fn test_try_extract_copy_from_not_stdin() {
    let parsed = crate::parse("COPY users FROM STDIN").unwrap();
    assert!(try_extract_copy_from(&parsed).unwrap().is_none());
}

#[test]
fn copy_from_accepts_options_turso_already_follows() {
    for sql in [
        "COPY t FROM '/tmp/d' WITH (ENCODING 'UTF8')",
        "COPY t FROM '/tmp/d' WITH (ENCODING 'utf-8')",
        "COPY t FROM '/tmp/d' WITH (FREEZE false)",
    ] {
        let parsed = crate::parse(sql).unwrap();
        assert!(try_extract_copy_from(&parsed).unwrap().is_some(), "{sql}");
    }
}

#[test]
fn fail_closed_copy_from_options() {
    for (sql, needle) in [
        ("COPY t FROM '/tmp/d' WITH (FORMAT csv)", "FORMAT csv"),
        ("COPY t FROM '/tmp/d' WITH (QUOTE '\"')", "QUOTE"),
        ("COPY t FROM '/tmp/d' WITH (ENCODING 'LATIN1')", "ENCODING"),
        ("COPY t FROM '/tmp/d' WITH (FORCE_NULL (a))", "FORCE_NULL"),
        ("COPY t FROM '/tmp/d' WITH (FREEZE)", "FREEZE"),
        ("COPY t FROM '/tmp/d' WHERE a > 1", "WHERE"),
        ("COPY t FROM '/tmp/d' WITH (FREEZE true)", "FREEZE"),
    ] {
        let parsed = crate::parse(sql).unwrap();
        let err = try_extract_copy_from(&parsed).expect_err(sql).to_string();
        assert!(
            err.contains("not supported") && err.contains(needle),
            "{sql}: {err}"
        );
    }
}

#[test]
fn fail_closed_copy_from_arguments() {
    for (sql, needle) in [
        ("COPY t FROM '/tmp/d' WITH (HEADER MATCH)", "HEADER value"),
        (
            "COPY t FROM '/tmp/d' WITH (DELIMITER '::')",
            "single one-byte",
        ),
        (
            "COPY t FROM '/tmp/d' WITH (DELIMITER '')",
            "single one-byte",
        ),
        (
            "COPY t FROM '/tmp/d' WITH (DELIMITER 'é')",
            "single one-byte",
        ),
    ] {
        let parsed = crate::parse(sql).unwrap();
        let err = try_extract_copy_from(&parsed).expect_err(sql).to_string();
        assert!(err.contains(needle), "{sql}: {err}");
    }
    for sql in [
        "COPY t FROM '/tmp/d' WITH (HEADER)",
        "COPY t FROM '/tmp/d' WITH (HEADER true, DELIMITER ',', NULL '')",
        "COPY t FROM '/tmp/d' WITH (HEADER off, FORMAT text)",
    ] {
        let parsed = crate::parse(sql).unwrap();
        assert!(try_extract_copy_from(&parsed).unwrap().is_some(), "{sql}");
    }
}

#[test]
fn test_try_extract_copy_from_with_columns() {
    let parsed = crate::parse("COPY users (id, name) FROM '/tmp/data.tsv'").unwrap();
    let copy = try_extract_copy_from(&parsed).unwrap().unwrap();
    let cols = copy.columns.unwrap();
    assert_eq!(cols, vec!["id", "name"]);
}

#[test]
fn test_create_sequence_cycle() {
    let translator = PostgreSQLTranslator::new();
    let sql = "CREATE SEQUENCE cyc_seq MINVALUE 1 MAXVALUE 3 CYCLE";
    let parse_result = crate::parse(sql).unwrap();
    let stmt = translator.translate(&parse_result).unwrap();
    match stmt {
        ast::Stmt::CreateSequence { cycle, .. } => {
            assert!(cycle, "CYCLE should be true");
        }
        other => panic!("Expected CreateSequence, got {other:?}"),
    }
}

#[test]
fn test_recursive_cte_cycle_clause_rejected() {
    let translator = PostgreSQLTranslator::new();
    let sql = "WITH RECURSIVE walk(dst) AS (
            SELECT 1 UNION ALL SELECT w.dst + 1 FROM walk w WHERE w.dst < 3
        ) CYCLE dst SET is_cycle USING path
        SELECT * FROM walk";
    let parse_result = crate::parse(sql).unwrap();
    let err = translator.translate(&parse_result).unwrap_err();
    assert!(
        err.to_string().contains("CYCLE clause"),
        "expected CYCLE clause rejection, got: {err}"
    );
}

#[test]
fn test_recursive_cte_search_clause_rejected() {
    let translator = PostgreSQLTranslator::new();
    let sql = "WITH RECURSIVE walk(dst) AS (
            SELECT 1 UNION ALL SELECT w.dst + 1 FROM walk w WHERE w.dst < 3
        ) SEARCH DEPTH FIRST BY dst SET ordercol
        SELECT * FROM walk";
    let parse_result = crate::parse(sql).unwrap();
    let err = translator.translate(&parse_result).unwrap_err();
    assert!(
        err.to_string().contains("SEARCH clause"),
        "expected SEARCH clause rejection, got: {err}"
    );
}

#[test]
fn with_clause_kept_on_set_operations_and_values() {
    for sql in [
        "WITH c AS (SELECT 1 AS x) SELECT x FROM c UNION SELECT 2",
        "WITH c AS (SELECT 1 AS x) VALUES ((SELECT x FROM c))",
    ] {
        let parsed = crate::parse(sql).unwrap();
        let ast::Stmt::Select(select) = PostgreSQLTranslator::new().translate(&parsed).unwrap()
        else {
            panic!("{sql}: expected SELECT");
        };
        assert!(select.with.is_some(), "{sql}: WITH clause was dropped");
    }
}

#[test]
fn create_role_refuses_options_it_does_not_support() {
    for (sql, keyword) in [
        ("CREATE ROLE r LOGIN", "LOGIN"),
        ("CREATE ROLE r SUPERUSER", "SUPERUSER"),
        ("CREATE ROLE r CREATEDB", "CREATEDB"),
        ("CREATE ROLE r CREATEROLE", "CREATEROLE"),
        ("CREATE ROLE r REPLICATION", "REPLICATION"),
        ("CREATE ROLE r PASSWORD 'x'", "PASSWORD"),
        ("CREATE ROLE r CONNECTION LIMIT 1", "CONNECTION LIMIT"),
        ("CREATE ROLE r VALID UNTIL '2030-01-01'", "VALID UNTIL"),
        ("CREATE ROLE r IN ROLE other", "IN ROLE"),
        ("CREATE ROLE r BYPASSRLS LOGIN", "LOGIN"),
    ] {
        assert_not_supported(sql, &format!("CREATE ROLE option {keyword} "));
    }
}

#[test]
fn create_role_accepts_nologin() {
    for sql in [
        "CREATE ROLE r NOLOGIN",
        "CREATE ROLE r WITH NOLOGIN",
        "CREATE ROLE r NOLOGIN BYPASSRLS",
    ] {
        let parsed = crate::parse(sql).unwrap();
        let translated = PostgreSQLTranslator::new()
            .translate_with_prereqs(&parsed)
            .unwrap();
        assert!(
            matches!(
                &translated.cmd,
                ast::Cmd::Stmt(ast::Stmt::CreateRole { role_name, .. }) if role_name == "r"
            ),
            "{sql}: {:?}",
            translated.cmd
        );
    }
}

#[test]
fn drop_role_keeps_how_each_role_is_named() {
    let parsed = crate::parse("DROP ROLE IF EXISTS r, \"R\", CURRENT_USER, public").unwrap();
    let translated = PostgreSQLTranslator::new()
        .translate_with_prereqs(&parsed)
        .unwrap();

    let ast::Cmd::Stmt(ast::Stmt::DropRole { if_exists, roles }) = &translated.cmd else {
        panic!("DROP ROLE translated to {:?}", translated.cmd);
    };
    assert!(*if_exists);
    assert_eq!(
        roles,
        &vec![
            ast::Grantee::Role(ast::RoleSpec::Name("r".to_string())),
            ast::Grantee::Role(ast::RoleSpec::Name("R".to_string())),
            ast::Grantee::Role(ast::RoleSpec::CurrentRole),
            ast::Grantee::Public,
        ]
    );
}

#[test]
fn create_role_reads_inherit() {
    for (sql, inherit) in [
        ("CREATE ROLE r", true),
        ("CREATE ROLE r INHERIT", true),
        ("CREATE ROLE r NOINHERIT", false),
        ("CREATE ROLE r WITH NOLOGIN NOINHERIT BYPASSRLS", false),
    ] {
        let parsed = crate::parse(sql).unwrap();
        let translated = PostgreSQLTranslator::new()
            .translate_with_prereqs(&parsed)
            .unwrap();
        assert!(
            matches!(
                &translated.cmd,
                ast::Cmd::Stmt(ast::Stmt::CreateRole { options, .. }) if options.inherit == inherit
            ),
            "{sql}: {:?}",
            translated.cmd
        );
    }
}

#[test]
fn create_role_reads_bypassrls() {
    for (sql, bypassrls) in [
        ("CREATE ROLE r", false),
        ("CREATE ROLE r BYPASSRLS", true),
        ("CREATE ROLE r WITH BYPASSRLS", true),
        ("CREATE ROLE r NOBYPASSRLS", false),
    ] {
        let parsed = crate::parse(sql).unwrap();
        let translated = PostgreSQLTranslator::new()
            .translate_with_prereqs(&parsed)
            .unwrap();
        assert!(
            matches!(
                &translated.cmd,
                ast::Cmd::Stmt(ast::Stmt::CreateRole { options, .. }) if options.bypassrls == bypassrls
            ),
            "{sql}: {:?}",
            translated.cmd
        );
    }
}

fn assert_not_supported(sql: &str, needle: &str) {
    let parsed = crate::parse(sql).unwrap();
    let err = PostgreSQLTranslator::new()
        .translate_with_prereqs(&parsed)
        .expect_err(sql)
        .to_string();
    assert!(
        err.contains("not supported") && err.contains(needle),
        "{sql}: expected a not-supported error mentioning {needle:?}, got: {err}"
    );
}

#[test]
fn a_quoted_information_schema_name_in_another_case_is_not_the_information_schema() {
    for sql in [
        "SELECT * FROM \"INFORMATION_SCHEMA\".tables",
        "SELECT * FROM information_schema.\"Tables\"",
    ] {
        let parsed = crate::parse(sql).unwrap();
        let translated = PostgreSQLTranslator::new()
            .translate_with_prereqs(&parsed)
            .unwrap();
        assert!(
            !format!("{translated:?}").contains("pg_information_schema_"),
            "{sql}: {translated:?}"
        );
    }
}

fn assert_rejected(sql: &str, needle: &str) {
    let parsed = crate::parse(sql).unwrap();
    let err = PostgreSQLTranslator::new()
        .translate_with_prereqs(&parsed)
        .expect_err(sql)
        .to_string();
    assert!(
        err.contains(needle),
        "{sql}: expected an error mentioning {needle:?}, got: {err}"
    );
}

fn assert_translates(sql: &str) {
    let parsed = crate::parse(sql).unwrap();
    if let Err(err) = PostgreSQLTranslator::new().translate_with_prereqs(&parsed) {
        panic!("{sql}: {err}");
    }
}

#[test]
fn fail_closed_deferrable_constraints() {
    for sql in [
            "CREATE TABLE c (pid int REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TABLE c (pid int REFERENCES p(id) DEFERRABLE)",
            "CREATE TABLE c (pid int, FOREIGN KEY (pid) REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TABLE c (id int, UNIQUE (id) DEFERRABLE)",
            "CREATE TABLE c (pid int UNIQUE DEFERRABLE)",
        ] {
            assert_not_supported(sql, "DEFERRABLE");
        }
    assert_translates(
        "CREATE TABLE c (pid int REFERENCES p(id) NOT DEFERRABLE INITIALLY IMMEDIATE)",
    );
}

#[test]
fn fail_closed_not_valid_constraints() {
    assert_not_supported(
        "CREATE TABLE c (pid int, FOREIGN KEY (pid) REFERENCES p(id) NOT VALID)",
        "NOT VALID",
    );
    assert_not_supported(
        "CREATE TABLE c (a int, CHECK (a > 0) NOT VALID)",
        "NOT VALID",
    );
}

#[test]
fn fail_closed_no_inherit_constraints() {
    assert_not_supported(
        "CREATE TABLE c (a int CHECK (a > 0) NO INHERIT)",
        "NO INHERIT",
    );
    assert_not_supported(
        "CREATE TABLE c (a int, CHECK (a > 0) NO INHERIT)",
        "NO INHERIT",
    );
}

#[test]
fn fail_closed_fk_match_type() {
    assert_not_supported(
        "CREATE TABLE c (a int, b int, FOREIGN KEY (a, b) REFERENCES p(x, y) MATCH FULL)",
        "MATCH FULL",
    );
    assert_not_supported(
        "CREATE TABLE c (a int REFERENCES p(x) MATCH FULL)",
        "MATCH FULL",
    );
    assert_translates("CREATE TABLE c (a int REFERENCES p(x) MATCH SIMPLE)");
}

#[test]
fn fail_closed_fk_delete_set_columns() {
    assert_not_supported(
            "CREATE TABLE c (t int, a int, FOREIGN KEY (t, a) REFERENCES p(t, a) ON DELETE SET NULL (a))",
            "column list",
        );
    assert_translates(
        "CREATE TABLE c (t int, a int, FOREIGN KEY (t, a) REFERENCES p(t, a) ON DELETE SET NULL)",
    );
}

#[test]
fn fail_closed_nulls_not_distinct_constraint() {
    assert_not_supported(
        "CREATE TABLE c (a int UNIQUE NULLS NOT DISTINCT)",
        "NULLS NOT DISTINCT",
    );
    assert_not_supported(
        "CREATE TABLE c (a int, UNIQUE NULLS NOT DISTINCT (a))",
        "NULLS NOT DISTINCT",
    );
}

#[test]
fn fail_closed_constraint_index_clauses() {
    assert_not_supported(
        "CREATE TABLE c (a int, b int, UNIQUE (a) INCLUDE (b))",
        "INCLUDE",
    );
    assert_not_supported(
        "CREATE TABLE c (a int, PRIMARY KEY (a) WITH (fillfactor = 70))",
        "storage parameters",
    );
    assert_not_supported(
        "CREATE TABLE c (a int, UNIQUE (a) USING INDEX TABLESPACE ts)",
        "TABLESPACE",
    );
}

#[test]
fn fail_closed_fk_other_database() {
    assert_not_supported(
        "CREATE TABLE c (a int REFERENCES db.other.p(id))",
        "another database",
    );
    assert_not_supported(
        "ALTER TABLE c ADD COLUMN a int REFERENCES db.other.p(id)",
        "another database",
    );
    assert_not_supported(
        "CREATE TABLE c (a int REFERENCES other.p(id))",
        "replaced by its mangled name",
    );
    assert_not_supported(
        "CREATE TABLE s.c (a int, FOREIGN KEY (a) REFERENCES p2.p(id))",
        "replaced by its mangled name",
    );
    assert_not_supported(
        "CREATE TABLE public.c (a int REFERENCES public.p(id))",
        "replaced by its mangled name",
    );
    assert_translates("CREATE TABLE s.c (a int REFERENCES __turso_ns1_p(id))");
}

#[test]
fn fail_closed_create_table_column_constraint_kinds() {
    assert_translates("CREATE TABLE t (id int GENERATED ALWAYS AS IDENTITY)");
    assert_translates("CREATE TABLE t (id int GENERATED BY DEFAULT AS IDENTITY)");
    assert_translates("CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) STORED)");
    assert_translates("CREATE TABLE t (a int NULL)");
}

#[test]
fn test_stored_generated_column_emits_generated_constraint() {
    let sql = "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) STORED)";
    let parsed = crate::parse(sql).unwrap();
    let result = PostgreSQLTranslator::new()
        .translate_with_prereqs(&parsed)
        .expect("translation must succeed");
    let output = result.cmd.to_string();
    assert!(
        output.contains("AS (a * 2) STORED"),
        "STORED generated column must keep its expression: {output}"
    );
}

#[test]
fn test_identity_columns_emit_sequence_and_default() {
    let sql = "CREATE TABLE orders (id int GENERATED ALWAYS AS IDENTITY, name text)";
    let parsed = crate::parse(sql).unwrap();
    let result = PostgreSQLTranslator::new()
        .translate_with_prereqs(&parsed)
        .expect("translation must succeed");
    let output = format!(
        "{} {}",
        result
            .prereqs
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(" "),
        result.cmd
    );
    assert!(
        output.contains("nextval"),
        "IDENTITY column must emit a nextval() DEFAULT: {output}"
    );
    assert!(
        output.contains("orders_id_seq"),
        "IDENTITY column must create a sequence named orders_id_seq: {output}"
    );
}

#[test]
fn fail_closed_alter_table_column_constraint_kinds() {
    assert_not_supported("ALTER TABLE t ADD COLUMN a int CHECK (a > 0)", "CHECK");
    assert_not_supported(
        "ALTER TABLE t ADD COLUMN a int REFERENCES p(id)",
        "REFERENCES",
    );
    assert_not_supported(
        "ALTER TABLE t ADD COLUMN a int GENERATED ALWAYS AS IDENTITY",
        "AS IDENTITY",
    );
    assert_not_supported("ALTER TABLE t ADD COLUMN v int UNIQUE", "UNIQUE");
    assert_not_supported("ALTER TABLE t ADD COLUMN v text PRIMARY KEY", "PRIMARY KEY");
    assert_translates("ALTER TABLE t ADD COLUMN a int NOT NULL DEFAULT 0");
}

#[test]
fn fail_closed_create_table_elements() {
    assert_not_supported(
        "CREATE TABLE t (a int, EXCLUDE USING gist (a WITH =))",
        "EXCLUDE",
    );
    assert_not_supported("CREATE TABLE t (LIKE other)", "LIKE");
    assert_not_supported("CREATE TABLE t (a int, LIKE other INCLUDING ALL)", "LIKE");
}

#[test]
fn fail_closed_temporary_table() {
    assert_not_supported("CREATE TEMP TABLE t (a int)", "TEMPORARY");
    assert_not_supported("CREATE TEMPORARY TABLE t (a int)", "TEMPORARY");
    assert_translates("CREATE UNLOGGED TABLE t (a int)");
}

#[test]
fn fail_closed_inheritance_and_partitioning() {
    assert_not_supported("CREATE TABLE c (b int) INHERITS (p)", "INHERITS");
    assert_not_supported(
        "CREATE TABLE t (a int) PARTITION BY RANGE (a)",
        "partitioning",
    );
    assert_not_supported(
        "CREATE TABLE t1 PARTITION OF t FOR VALUES FROM (1) TO (10)",
        "partitioning",
    );
    assert_not_supported("CREATE TABLE t OF mytype", "OF type");
}

#[test]
fn fail_closed_create_table_storage_clauses() {
    assert_not_supported(
        "CREATE TABLE t (a int) WITH (fillfactor = 70)",
        "storage parameters",
    );
    assert_not_supported("CREATE TABLE t (a int) TABLESPACE ts", "TABLESPACE");
    assert_not_supported("CREATE TABLE t (a int) USING columnar", "access method");
    assert_translates("CREATE TABLE t (a int) USING heap");
}

#[test]
fn fail_closed_on_commit() {
    assert_not_supported("CREATE TEMP TABLE t (a int) ON COMMIT DROP", "TEMPORARY");
}

#[test]
fn fail_closed_column_collate() {
    assert_not_supported("CREATE TABLE t (a text COLLATE \"en_US\")", "COLLATE");
    assert_not_supported(
        "ALTER TABLE t ADD COLUMN a text COLLATE \"de-x-icu\"",
        "COLLATE",
    );
    assert_not_supported(
        "ALTER TABLE t ALTER COLUMN a TYPE text COLLATE \"en_US\"",
        "COLLATE",
    );
    assert_translates(
        "CREATE TABLE t (a text COLLATE \"C\", b text COLLATE pg_catalog.\"default\")",
    );
}

#[test]
fn fail_closed_multiple_references() {
    assert_not_supported(
        "CREATE TABLE t (a int REFERENCES p(id) REFERENCES q(id))",
        "multiple REFERENCES",
    );
}

#[test]
fn fail_closed_column_type_modifiers() {
    assert_not_supported("CREATE TABLE t (a timestamp(3))", "a type modifier");
    assert_not_supported("CREATE TABLE t (a time(0))", "a type modifier");
    assert_not_supported(
        "ALTER TABLE t ADD COLUMN a timestamptz(0)",
        "a type modifier",
    );
    assert_not_supported(
        "CREATE TABLE t (a mytype('x'))",
        "non-integer type modifier",
    );
    assert_translates("CREATE TABLE t (a varchar(3), b numeric(10, 2), c text, d int[])");
}

#[test]
fn fail_closed_add_column_serial() {
    assert_not_supported(
        "ALTER TABLE t ADD COLUMN id serial",
        "serial in ALTER TABLE",
    );
    assert_not_supported(
        "ALTER TABLE t ALTER COLUMN id TYPE bigserial",
        "bigserial in ALTER TABLE",
    );
}

#[test]
fn fail_closed_alter_table_multiple_subcommands() {
    assert_not_supported(
        "ALTER TABLE t ADD COLUMN a int, ADD COLUMN b int",
        "multiple subcommands",
    );
}

#[test]
fn fail_closed_alter_table_if_exists_and_cascade() {
    assert_not_supported("ALTER TABLE IF EXISTS t ADD COLUMN a int", "IF EXISTS");
    assert_not_supported(
        "ALTER TABLE t ADD COLUMN IF NOT EXISTS a int",
        "IF [NOT] EXISTS",
    );
    assert_not_supported("ALTER TABLE t DROP COLUMN IF EXISTS a", "IF [NOT] EXISTS");
    assert_not_supported("ALTER TABLE t DROP COLUMN a CASCADE", "CASCADE");
    assert_translates("ALTER TABLE t DROP COLUMN a RESTRICT");
}

#[test]
fn fail_closed_alter_table_add_constraint() {
    assert_not_supported("ALTER TABLE t ADD PRIMARY KEY (a)", "PRIMARY KEY");
    assert_not_supported(
        "ALTER TABLE t ADD CONSTRAINT c EXCLUDE USING btree (a WITH =)",
        "EXCLUDE",
    );
    assert_not_supported("ALTER TABLE t ADD CONSTRAINT c NOT NULL a", "NOT NULL");
    assert_not_supported("ALTER TABLE t ADD CHECK (a > 0) NOT VALID", "NOT VALID");
    assert_not_supported(
        "ALTER TABLE t ADD FOREIGN KEY (a) REFERENCES p (id) NOT VALID",
        "NOT VALID",
    );
    assert_not_supported(
        "ALTER TABLE t ADD CONSTRAINT c UNIQUE USING INDEX i",
        "USING INDEX",
    );
    assert_translates("ALTER TABLE ONLY t ADD CONSTRAINT c UNIQUE (a)");
    assert_translates("ALTER TABLE t ADD CHECK (a > 0)");
    assert_translates("ALTER TABLE t ADD FOREIGN KEY (a) REFERENCES p (id)");
}

#[test]
fn alter_table_add_constraint_without_a_name_gets_the_postgresql_name() {
    let unused = |_: &str| NameUse::default();
    assert_eq!(
        name_of_added_constraint("ALTER TABLE t ADD UNIQUE (a, b)", unused),
        Ok("t_a_b_key".to_owned())
    );
    assert_eq!(
        name_of_added_constraint("ALTER TABLE t ADD FOREIGN KEY (a) REFERENCES p", unused),
        Ok("t_a_fkey".to_owned())
    );
    assert_eq!(
        name_of_added_constraint("ALTER TABLE t ADD CHECK (a > 0)", unused),
        Ok("t_a_check".to_owned())
    );
    assert_eq!(
        name_of_added_constraint("ALTER TABLE t ADD CHECK (a > b)", unused),
        Ok("t_check".to_owned())
    );
    // The index of a UNIQUE constraint gets the name of the constraint, so
    // a UNIQUE constraint cannot use the name of a relation. A CHECK
    // constraint can use it.
    let relations = |name: &str| NameUse {
        relation: name == "t_a_key" || name == "t_a_check",
        ..NameUse::default()
    };
    assert_eq!(
        name_of_added_constraint("ALTER TABLE t ADD UNIQUE (a)", relations),
        Ok("t_a_key1".to_owned())
    );
    assert_eq!(
        name_of_added_constraint("ALTER TABLE t ADD CHECK (a > 0)", relations),
        Ok("t_a_check".to_owned())
    );
    let constraints = |name: &str| NameUse {
        constraint: name == "t_a_check" || name == "t_a_check1",
        ..NameUse::default()
    };
    assert_eq!(
        name_of_added_constraint("ALTER TABLE t ADD CHECK (a > 0)", constraints),
        Ok("t_a_check2".to_owned())
    );
}

#[test]
fn alter_table_add_constraint_refuses_a_foreign_key_name_in_use() {
    let foreign_key = "ALTER TABLE t ADD CONSTRAINT x FOREIGN KEY (a) REFERENCES p";
    // A constraint of another table can have the name of a foreign key,
    // but a constraint of the table itself cannot.
    let other_table = |_: &str| NameUse {
        constraint: true,
        ..NameUse::default()
    };
    assert_eq!(
        name_of_added_constraint(foreign_key, other_table),
        Ok("x".to_owned())
    );
    let same_table = |_: &str| NameUse {
        relation: true,
        constraint: true,
        constraint_of_table: true,
    };
    assert_eq!(
        name_of_added_constraint(foreign_key, same_table),
        Err(format!(
            "{ERRCODE_DUPLICATE_OBJECT}: constraint \"x\" for relation \"t\" already exists"
        ))
    );
    // PostgreSQL checks the name of a UNIQUE or CHECK constraint after
    // its columns and expression, which the engine checks. So the
    // translator keeps that name, and the catalog checks it.
    assert_eq!(
        name_of_added_constraint("ALTER TABLE t ADD CONSTRAINT x UNIQUE (a)", same_table),
        Ok("x".to_owned())
    );
    assert_eq!(
        name_of_added_constraint("ALTER TABLE t ADD CONSTRAINT x CHECK (a > 0)", same_table),
        Ok("x".to_owned())
    );
}

#[test]
fn create_table_reports_the_names_that_it_chooses() {
    let sql = "CREATE TABLE s.t (a int REFERENCES p CHECK (a > 0), \
                   CONSTRAINT t_a_fkey1 FOREIGN KEY (a) REFERENCES p, CHECK (a < 9))";
    let parsed = crate::parse(sql).unwrap();
    // A constraint of the schema has the name t_a_fkey, and a constraint
    // of the statement has the name t_a_fkey1.
    let translated = PostgreSQLTranslator::new()
        .with_constraint_name_check(|schema, table, name| {
            assert_eq!((schema, table), (Some("s"), "t"));
            NameUse {
                relation: name == "t_a_check",
                constraint: name == "t_a_fkey",
                constraint_of_table: false,
            }
        })
        .translate_with_prereqs(&parsed)
        .unwrap();
    let chosen: Vec<(&str, &str)> = translated
        .chosen_constraint_names
        .iter()
        .map(|(location, name)| (&sql[*location..*location + 5], name.as_str()))
        .collect();
    assert_eq!(
        chosen,
        [
            ("REFER", "t_a_fkey2"),
            ("CHECK", "t_a_check"),
            ("CHECK", "t_a_check1")
        ]
    );
}

/// Translates `sql`, an ALTER TABLE ADD CONSTRAINT statement, for a schema
/// that uses each name as `name_use` says. Returns the name of the new
/// constraint, or the SQLSTATE and the message of the error.
fn name_of_added_constraint(
    sql: &str,
    name_use: impl Fn(&str) -> NameUse + 'static,
) -> Result<String, String> {
    let parsed = crate::parse(sql).unwrap();
    let translated = PostgreSQLTranslator::new()
        .with_constraint_name_check(move |_, _, name| name_use(name))
        .translate_with_prereqs(&parsed)
        .map_err(|err| match err {
            ParseError::Sqlstate {
                sqlstate, message, ..
            } => format!("{sqlstate}: {message}"),
            other => panic!("{sql}: an error without a SQLSTATE: {other}"),
        })?;
    match translated.cmd {
        ast::Cmd::Stmt(ast::Stmt::AlterTable(ast::AlterTable {
            body: ast::AlterTableBody::AddConstraint(constraint),
            ..
        })) => Ok(constraint
            .name
            .expect("the translator names each constraint that it adds")
            .as_str()
            .to_owned()),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn fail_closed_alter_non_table() {
    assert_not_supported("ALTER VIEW v ALTER COLUMN a SET DEFAULT 1", "ALTER VIEW");
    assert_not_supported(
        "ALTER FOREIGN TABLE f ADD COLUMN a int",
        "ALTER FOREIGNTABLE",
    );
    assert_not_supported(
        "ALTER MATERIALIZED VIEW m ALTER COLUMN a SET STATISTICS 1",
        "ALTER MATVIEW",
    );
}

#[test]
fn fail_closed_alter_column_type_using() {
    assert_not_supported(
        "ALTER TABLE t ALTER COLUMN a TYPE int USING a::int * 10",
        "USING",
    );
    assert_not_supported(
        "ALTER TABLE t ALTER COLUMN a TYPE bigint",
        "ALTER COLUMN ... TYPE",
    );
}

#[test]
fn fail_closed_rename() {
    assert_not_supported(
        "ALTER VIEW v RENAME COLUMN a TO b",
        "ALTER VIEW ... RENAME COLUMN",
    );
    assert_not_supported("ALTER TABLE IF EXISTS t RENAME TO u", "IF EXISTS");
    assert_not_supported("ALTER TABLE IF EXISTS t RENAME COLUMN a TO b", "IF EXISTS");
    assert_translates("ALTER TABLE t RENAME COLUMN a TO b");
    assert_translates("ALTER TABLE t RENAME TO u");
}

#[test]
fn fail_closed_transaction_options() {
    assert_translates("BEGIN READ ONLY");
    assert_translates("START TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY");
    assert_not_supported("COMMIT AND CHAIN", "AND CHAIN");
    assert_not_supported("ROLLBACK AND CHAIN", "AND CHAIN");
    assert_translates("COMMIT AND NO CHAIN");
}

#[test]
fn set_transaction_access_mode_detects_access_modes() {
    let set_rw = crate::parse("SET TRANSACTION READ WRITE").unwrap();
    let set_ro = crate::parse("SET TRANSACTION READ ONLY").unwrap();
    let set_iso_only = crate::parse("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").unwrap();
    let set_rw_with_iso =
        crate::parse("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ WRITE").unwrap();
    let begin_ro = crate::parse("BEGIN READ ONLY").unwrap();
    let commit = crate::parse("COMMIT").unwrap();
    let select = crate::parse("SELECT 1").unwrap();
    assert_eq!(set_transaction_access_mode(&set_rw), Some(false));
    assert_eq!(set_transaction_access_mode(&set_ro), Some(true));
    assert_eq!(set_transaction_access_mode(&set_iso_only), None);
    assert_eq!(set_transaction_access_mode(&set_rw_with_iso), Some(false));
    assert_eq!(set_transaction_access_mode(&begin_ro), None);
    assert_eq!(set_transaction_access_mode(&commit), None);
    assert_eq!(set_transaction_access_mode(&select), None);
}

#[test]
fn set_transaction_access_mode_uses_last_access_mode_option() {
    // PostgreSQL applies the last access-mode option when multiple are given.
    let rw_then_ro = crate::parse("SET TRANSACTION READ WRITE, READ ONLY").unwrap();
    let ro_then_rw = crate::parse("SET TRANSACTION READ ONLY, READ WRITE").unwrap();
    assert_eq!(set_transaction_access_mode(&rw_then_ro), Some(true));
    assert_eq!(set_transaction_access_mode(&ro_then_rw), Some(false));
}

#[test]
fn fail_closed_index_access_method() {
    assert_not_supported("CREATE INDEX i ON t USING gin (a)", "USING gin");
    assert_not_supported("CREATE INDEX i ON t USING hash (a)", "USING hash");
    assert_translates("CREATE INDEX i ON t USING btree (a)");
}

#[test]
fn fail_closed_index_include() {
    assert_not_supported("CREATE INDEX i ON t (a) INCLUDE (b)", "INCLUDE");
}

#[test]
fn fail_closed_index_nulls_not_distinct() {
    assert_not_supported(
        "CREATE UNIQUE INDEX i ON t (a) NULLS NOT DISTINCT",
        "NULLS NOT DISTINCT",
    );
}

#[test]
fn fail_closed_index_storage_clauses() {
    assert_not_supported(
        "CREATE INDEX i ON t (a) WITH (fillfactor = 70)",
        "storage parameters",
    );
    assert_not_supported("CREATE INDEX i ON t (a) TABLESPACE ts", "TABLESPACE");
}

#[test]
fn fail_closed_index_element_clauses() {
    assert_not_supported(
        "CREATE INDEX i ON t (a COLLATE \"en_US\")",
        "COLLATE in CREATE INDEX",
    );
    assert_not_supported(
        "CREATE INDEX i ON t (a text_pattern_ops)",
        "an operator class in CREATE INDEX",
    );
    assert_translates("CREATE INDEX i ON t (a DESC NULLS LAST, (lower(b)))");
}

#[test]
fn fail_closed_drop_multiple_objects() {
    assert_not_supported("DROP TABLE a, b", "several objects");
    assert_not_supported("DROP INDEX IF EXISTS i1, i2", "several objects");
    assert_not_supported("DROP VIEW v1, v2", "several objects");
}

#[test]
fn fail_closed_drop_cascade() {
    assert_not_supported("DROP TABLE t CASCADE", "CASCADE");
    assert_not_supported("DROP TYPE mood CASCADE", "CASCADE");
    assert_translates("DROP TABLE t RESTRICT");
}

#[test]
fn fail_closed_drop_names() {
    assert_not_supported("DROP TABLE db.s.t", "cross-database");
    assert_not_supported("DROP TYPE other.mood", "schema-qualified type");
    assert_not_supported("DROP DOMAIN other.d", "schema-qualified type");
    assert_translates("DROP TYPE public.mood");
    assert_translates("DROP TABLE public.t");
}

#[test]
fn fail_closed_insert_several_all_default_rows() {
    assert_not_supported(
        "INSERT INTO t (a) VALUES (DEFAULT), (DEFAULT)",
        "several rows whose values are all DEFAULT",
    );
    assert_translates("INSERT INTO t (a) VALUES (DEFAULT)");
    assert_translates("INSERT INTO t (a, b) VALUES (DEFAULT, 1), (DEFAULT, 2)");
}

#[test]
fn fail_closed_truncate() {
    assert_not_supported("TRUNCATE a, b", "several tables");
    assert_not_supported("TRUNCATE t RESTART IDENTITY", "RESTART IDENTITY");
    assert_not_supported("TRUNCATE t CASCADE", "CASCADE");
    assert_translates("TRUNCATE TABLE t CONTINUE IDENTITY RESTRICT");
}

#[test]
fn create_view_is_not_supported() {
    for sql in [
        "CREATE VIEW v AS SELECT 1",
        "CREATE VIEW v (p) AS SELECT a FROM t",
        "CREATE OR REPLACE VIEW v AS SELECT 1",
        "CREATE TEMP VIEW v AS SELECT 1",
        "CREATE UNLOGGED VIEW v AS SELECT 1",
        "CREATE VIEW v WITH (security_barrier = true) AS SELECT 1",
        "CREATE VIEW v AS SELECT a FROM t WITH CHECK OPTION",
    ] {
        assert_not_supported(sql, "CREATE VIEW");
    }
}

#[test]
fn fail_closed_into_clause() {
    assert_not_supported("CREATE TEMP TABLE t AS SELECT 1 AS a", "temporary table");
    assert_not_supported("SELECT 1 AS a INTO TEMP t", "temporary table");
    assert_not_supported(
        "CREATE TABLE t WITH (fillfactor = 70) AS SELECT 1 AS a",
        "storage parameters",
    );
    assert_not_supported(
        "CREATE TABLE t TABLESPACE ts AS SELECT 1 AS a",
        "TABLESPACE",
    );
    assert_not_supported(
        "CREATE MATERIALIZED VIEW m USING columnar AS SELECT 1 AS a",
        "access method",
    );
    assert_not_supported(
        "CREATE MATERIALIZED VIEW m TABLESPACE ts AS SELECT 1 AS a",
        "TABLESPACE",
    );
    assert_translates("CREATE UNLOGGED TABLE t AS SELECT 1 AS a");
}

#[test]
fn fail_closed_matview_with_no_data() {
    assert_not_supported(
        "CREATE MATERIALIZED VIEW m AS SELECT 1 AS a WITH NO DATA",
        "WITH NO DATA",
    );
    assert_translates("CREATE TABLE t AS SELECT 1 AS a WITH NO DATA");
}

#[test]
fn fail_closed_insert_column_indirection() {
    assert_not_supported("INSERT INTO t (a[1]) VALUES (5)", "array element");
    assert_not_supported("INSERT INTO t (c.f) VALUES (5)", "array element");
}

#[test]
fn fail_closed_update_set_indirection() {
    assert_not_supported("UPDATE t SET a[1] = 5", "array element");
    assert_not_supported("UPDATE t SET c.f = 5", "array element");
}

#[test]
fn fail_closed_update_from_returning_star() {
    assert_not_supported(
        "UPDATE t SET a = u.a FROM u WHERE t.id = u.id RETURNING *",
        "RETURNING * on UPDATE ... FROM",
    );
    assert_translates("UPDATE t SET a = u.a FROM u WHERE t.id = u.id RETURNING t.*, a");
    assert_translates("UPDATE t SET a = 1 RETURNING *");
}

#[test]
fn fail_closed_duplicate_target_columns() {
    for sql in [
        "INSERT INTO p (id, id) VALUES (7, 8)",
        "INSERT INTO p (id, ID) VALUES (7, 8)",
        "UPDATE p SET v = 1, v = 2",
        "INSERT INTO p VALUES (1) ON CONFLICT (id) DO UPDATE SET v = 1, v = 2",
    ] {
        let parsed = crate::parse(sql).unwrap();
        let err = PostgreSQLTranslator::new()
            .translate(&parsed)
            .expect_err(sql)
            .to_string();
        assert!(err.contains("specified more than once"), "{sql}: {err}");
    }
}

#[test]
fn fail_closed_overriding() {
    assert_translates("INSERT INTO t OVERRIDING SYSTEM VALUE VALUES (1)");
    assert_not_supported(
        "INSERT INTO t OVERRIDING USER VALUE VALUES (1)",
        "OVERRIDING USER VALUE",
    );
}

#[test]
fn fail_closed_delete_using() {
    assert_not_supported(
        "DELETE FROM t USING u WHERE t.id = u.id",
        "DELETE ... USING",
    );
}

#[test]
fn fail_closed_insert_values_clauses() {
    assert_not_supported(
        "INSERT INTO t (VALUES (2), (1) ORDER BY 1 LIMIT 1)",
        "INSERT ... VALUES",
    );
    assert_translates("INSERT INTO t (WITH c AS (SELECT 1) VALUES (1))");
    assert_translates("WITH c AS (SELECT 1) INSERT INTO t VALUES (1)");
}

#[test]
fn fail_closed_insert_defaults() {
    assert_eq!(
        translate_to_sql("INSERT INTO t VALUES (DEFAULT, 5)"),
        "INSERT INTO t VALUES (DEFAULT, 5)"
    );
    assert_eq!(
        translate_to_sql("INSERT INTO t DEFAULT VALUES"),
        "INSERT INTO t DEFAULT VALUES"
    );
    assert_not_supported(
        "INSERT INTO t DEFAULT VALUES ON CONFLICT DO NOTHING",
        "ON CONFLICT",
    );
    assert_not_supported(
        "INSERT INTO t (a) VALUES (DEFAULT) ON CONFLICT DO NOTHING",
        "ON CONFLICT",
    );
    assert_translates("INSERT INTO t (a, b) VALUES (DEFAULT, 5)");
    assert_translates("INSERT INTO t (a, b) VALUES (DEFAULT, 1), (5, 2)");
    assert_translates("INSERT INTO t (a) VALUES (DEFAULT)");
}

#[test]
fn reject_insert_values_with_different_row_lengths() {
    let sql = "INSERT INTO t VALUES (1), (2, 3), (4)";
    let parsed = crate::parse(sql).unwrap();
    let err = PostgreSQLTranslator::new()
        .translate(&parsed)
        .expect_err(sql)
        .to_string();
    assert!(
        err.contains("VALUES lists must all be the same length"),
        "{err}"
    );
}

#[test]
fn reject_insert_values_with_default_and_different_row_lengths() {
    let sql = "INSERT INTO t (a, b) VALUES (1, DEFAULT), (2)";
    let parsed = crate::parse(sql).unwrap();
    let err = PostgreSQLTranslator::new()
        .translate(&parsed)
        .expect_err(sql)
        .to_string();
    assert!(
        err.contains("VALUES lists must all be the same length"),
        "{err}"
    );
}

#[test]
fn reject_select_values_with_different_row_lengths() {
    let sql = "VALUES (1), (2, 3), (4)";
    let parsed = crate::parse(sql).unwrap();
    let err = PostgreSQLTranslator::new()
        .translate(&parsed)
        .expect_err(sql)
        .to_string();
    assert!(
        err.contains("VALUES lists must all be the same length"),
        "{err}"
    );
}

fn translate_to_sql(sql: &str) -> String {
    let parsed = crate::parse(sql).unwrap();
    PostgreSQLTranslator::new()
        .translate(&parsed)
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
        .to_string()
}

#[test]
fn fail_closed_schema_qualified_type_names() {
    assert_not_supported("SELECT '5'::foo.int4", "schema-qualified type name");
    assert_not_supported("SELECT CAST('5' AS foo.int4)", "schema-qualified type name");
    assert_not_supported("CREATE TABLE w (a foo.int4)", "schema-qualified type name");
    assert_translates("SELECT 'b'::public.mood");
    assert_translates("SELECT '5'::pg_catalog.int4");
    assert_translates("CREATE TABLE w (a public.mood)");
}

#[test]
fn right_nested_set_operations_become_subquery_members() {
    assert_eq!(
        translate_to_sql("SELECT 1 UNION SELECT 2 INTERSECT SELECT 3"),
        "SELECT 1 UNION SELECT * FROM (SELECT 2 INTERSECT SELECT 3)"
    );
    assert_eq!(
        translate_to_sql("SELECT 1 EXCEPT (SELECT 1 UNION SELECT 2)"),
        "SELECT 1 EXCEPT SELECT * FROM (SELECT 1 UNION SELECT 2)"
    );
    assert_eq!(
        translate_to_sql("SELECT 1 UNION SELECT 2 UNION ALL SELECT 3 EXCEPT SELECT 4"),
        "SELECT 1 UNION SELECT 2 UNION ALL SELECT 3 EXCEPT SELECT 4"
    );
    assert_eq!(
        translate_to_sql("(SELECT 1 UNION SELECT 2) INTERSECT SELECT 3"),
        "SELECT 1 UNION SELECT 2 INTERSECT SELECT 3"
    );
    assert_not_supported(
        "SELECT 1 UNION (SELECT 1 EXCEPT ALL SELECT 1)",
        "EXCEPT ALL",
    );
    assert_translates("SELECT 1 UNION ((SELECT 2 EXCEPT SELECT 1) UNION SELECT 3)");
    assert_translates("SELECT 1 UNION (SELECT 2 UNION (SELECT 3 UNION ALL SELECT 3))");
}

#[test]
fn fail_closed_intersect_except_all() {
    assert_not_supported("SELECT 1 INTERSECT ALL SELECT 1", "INTERSECT ALL");
    assert_not_supported("SELECT 1 EXCEPT ALL SELECT 1", "EXCEPT ALL");
}

#[test]
fn set_operation_operands_with_own_clauses_become_subqueries() {
    assert_eq!(
            translate_to_sql(
                "(SELECT a FROM t ORDER BY a LIMIT 1) UNION ALL (SELECT a FROM u ORDER BY a LIMIT 1)"
            ),
            "SELECT * FROM (SELECT a FROM t ORDER BY a NULLS LAST LIMIT 1) UNION ALL SELECT * FROM (SELECT a FROM u ORDER BY a NULLS LAST LIMIT 1)"
        );
    assert_eq!(
        translate_to_sql("((SELECT 1 UNION SELECT 2) LIMIT 1) UNION SELECT 3"),
        "SELECT * FROM (SELECT 1 UNION SELECT 2 LIMIT 1) UNION SELECT 3"
    );
    assert_eq!(
        translate_to_sql("(WITH c AS (SELECT 1 AS x) SELECT x FROM c) UNION SELECT 2"),
        "SELECT * FROM (WITH c AS (SELECT 1 x) SELECT x FROM c) UNION SELECT 2"
    );
    assert_eq!(
        translate_to_sql("SELECT a FROM t UNION SELECT a FROM u ORDER BY 1 LIMIT 2"),
        "SELECT a FROM t UNION SELECT a FROM u ORDER BY 1 NULLS LAST LIMIT 2"
    );
    assert_not_supported(
        "(SELECT 1, 2 LIMIT 1) UNION SELECT 3, 4",
        "without distinct column names",
    );
    assert_not_supported(
        "(SELECT a, a FROM t LIMIT 1) UNION SELECT 3, 4",
        "without distinct column names",
    );
    assert_not_supported(
        "(SELECT * FROM t, u LIMIT 1) UNION SELECT 1, 2",
        "without distinct column names",
    );
    assert_not_supported(
        "(WITH c AS (SELECT 1 AS a, 2 AS a) SELECT * FROM c LIMIT 1) UNION SELECT 3, 4",
        "without distinct column names",
    );
    assert_not_supported(
        "(SELECT b COLLATE \"C\", b FROM t LIMIT 1) UNION SELECT 'q', 'r'",
        "without distinct column names",
    );
    assert_translates("SELECT 1, 2 UNION (SELECT 3, 4 LIMIT 1)");
}

#[test]
fn fail_closed_locking_clause() {
    for sql in [
        "SELECT * FROM t FOR UPDATE",
        "SELECT * FROM t FOR SHARE NOWAIT",
        "SELECT * FROM t ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED",
        "SELECT * FROM t FOR NO KEY UPDATE OF t",
        "(SELECT a FROM t FOR UPDATE) UNION SELECT 1",
        "SELECT * FROM (SELECT * FROM t FOR UPDATE) s",
    ] {
        assert_not_supported(sql, "FOR UPDATE");
    }
}

#[test]
fn distinct_on_keeps_its_expressions() {
    let parsed = crate::parse("SELECT DISTINCT ON (a, b + 1) a, b FROM t").unwrap();
    let stmt = PostgreSQLTranslator::new().translate(&parsed).unwrap();
    assert_eq!(
        stmt.to_string(),
        "SELECT DISTINCT ON (a, b + 1) a, b FROM t"
    );
    assert_translates("SELECT DISTINCT ON (a) a FROM t UNION SELECT 1");
    assert_not_supported(
        "SELECT DISTINCT ON (a) a FROM t ORDER BY a COLLATE \"C\"",
        "COLLATE",
    );
    assert_not_supported(
        "SELECT DISTINCT ON (lower(a COLLATE \"C\")) a FROM t",
        "COLLATE",
    );
    assert_translates("SELECT DISTINCT a, b FROM t");
}

#[test]
fn fail_closed_fetch_with_ties() {
    assert_not_supported(
        "SELECT * FROM t ORDER BY a FETCH FIRST 3 ROWS WITH TIES",
        "WITH TIES",
    );
    assert_not_supported(
        "SELECT a FROM t UNION SELECT a FROM u ORDER BY 1 FETCH FIRST 1 ROW WITH TIES",
        "WITH TIES",
    );
    assert_translates("SELECT * FROM t ORDER BY a FETCH FIRST 3 ROWS ONLY");
}

#[test]
fn fail_closed_join_aliases() {
    assert_not_supported(
        "SELECT j.a FROM (a JOIN b ON a.id = b.id) AS j",
        "alias on a parenthesized JOIN",
    );
    assert_not_supported(
        "SELECT * FROM x JOIN (a JOIN b USING (id)) AS j ON x.id = j.id",
        "alias on a parenthesized JOIN",
    );
    assert_not_supported(
        "SELECT u.id FROM a JOIN b USING (id) AS u",
        "USING (...) AS alias",
    );
    assert_translates("SELECT * FROM a JOIN b USING (id)");
}

#[test]
fn fail_closed_from_column_aliases() {
    assert_not_supported(
        "SELECT x.a FROM t AS x(a, b)",
        "column alias list on a table",
    );
    assert_not_supported(
        "SELECT * FROM pg_options_to_table(ARRAY['a=1']) AS o(k, v)",
        "column alias list on a function",
    );
    assert_not_supported(
        "SELECT * FROM pg_options_to_table(ARRAY['a=1']) AS s(x)",
        "column alias list on a function",
    );
    assert_translates("SELECT * FROM current_schema() AS s(x)");
    assert_translates("SELECT * FROM json_each('{}') AS j(k, v)");
    assert_translates("SELECT * FROM version() WITH ORDINALITY AS v(a, b)");
    assert_translates("SELECT u.x FROM unnest(ARRAY[1, 2]) AS u(x)");
    assert_translates("SELECT x.a FROM t AS x");
    assert_translates("SELECT s.p FROM (SELECT 1, 2) AS s(p, q)");
    assert_translates("SELECT g.n FROM generate_series(1, 3) AS g(n)");
}

#[test]
fn fail_closed_record_column_typmods() {
    assert_not_supported(
        "SELECT * FROM jsonb_to_record('{\"a\":\"abc\"}') AS r(a varchar(1))",
        "type modifier in a column definition list",
    );
    assert_translates("SELECT * FROM jsonb_to_record('{\"a\":\"abc\"}') AS r(a text)");
}

#[test]
fn fail_closed_range_function_clauses() {
    assert_not_supported(
        "SELECT * FROM ROWS FROM (generate_series(1, 3), generate_series(1, 5))",
        "several functions",
    );
    assert_not_supported(
        "SELECT * FROM pg_options_to_table(ARRAY['a=1']) WITH ORDINALITY",
        "WITH ORDINALITY on pg_options_to_table()",
    );
    assert_not_supported(
        "SELECT * FROM generate_series(1, 3) WITH ORDINALITY AS ordinality",
        "two columns with the same name",
    );
    assert_translates("SELECT * FROM generate_series(1, 3) WITH ORDINALITY AS g(n, o)");
    assert_translates("SELECT * FROM unnest(ARRAY[1, 2]) WITH ORDINALITY AS u(x, o)");
    assert_translates(
        "SELECT * FROM ROWS FROM (json_to_recordset('[]') AS (a int)) WITH ORDINALITY",
    );
    assert_not_supported(
        "SELECT * FROM ROWS FROM (f() AS (a int, b text))",
        "column definition list on f()",
    );
    assert_rejected(
        "SELECT * FROM unnest(ARRAY[1]) AS u(a int)",
        "only allowed for functions returning",
    );
    assert_rejected(
        "SELECT * FROM unnest(ARRAY[1], ARRAY[2]) AS u(a int, b int)",
        "UNNEST() with multiple arguments",
    );
    assert_rejected(
        "SELECT * FROM generate_series(1, 3) AS g(a int)",
        "only allowed for functions returning",
    );
    assert_translates("SELECT * FROM ROWS FROM (json_to_record('{}') AS (a int)) AS r(x)");
    assert_not_supported(
        "SELECT * FROM f() AS t(a int, b text)",
        "column definition list on f()",
    );
    assert_translates("SELECT * FROM generate_series(1, 3)");
    assert_translates("SELECT * FROM ROWS FROM (generate_series(1, 3))");
}

#[test]
fn schema_qualified_functions_are_scalar_only() {
    // A function of a schema is one that a user defined. The frontend
    // looks it up by the schema and the name together.
    let parsed = crate::parse("SELECT myschema.f(1)").unwrap();
    let translated = PostgreSQLTranslator::new().translate(&parsed).unwrap();
    assert!(
        translated.to_string().contains("myschema.f"),
        "{translated}"
    );
    assert_eq!(split_function_name("myschema.f"), (Some("myschema"), "f"));
    assert_eq!(split_function_name("f"), (None, "f"));
    assert_not_supported(
        "SELECT * FROM myschema.generate_series(1, 3)",
        "schema-qualified function",
    );
    assert_translates("SELECT pg_catalog.lower('A')");
    assert_translates("SELECT * FROM pg_catalog.generate_series(1, 3)");
}

#[test]
fn fail_closed_substring_pattern() {
    assert_not_supported("SELECT substring('foobar' from 'o+')", "regular expression");
    assert_not_supported(
        "SELECT substring('foobar' similar '%#\"o_b#\"%' escape '#')",
        "SIMILAR pattern",
    );
    assert_not_supported(
        "SELECT substring('foobar' from 'o.b'::text)",
        "regular expression",
    );
    assert_not_supported(
        "SELECT substring('foobar' from 'o' || '.b')",
        "regular expression",
    );
    assert_translates("SELECT substring('foobar' from 2 for 3), substring('foobar', 2)");
}

#[test]
fn fail_closed_variadic() {
    assert_not_supported("SELECT concat(VARIADIC ARRAY['a', 'b'])", "VARIADIC");
}

#[test]
fn fail_closed_from_function_call_clauses() {
    assert_not_supported("SELECT * FROM f(VARIADIC ARRAY[1])", "function in FROM");
    assert_not_supported(
        "SELECT * FROM generate_series(DISTINCT 1, 3)",
        "function in FROM",
    );
}

#[test]
fn fail_closed_cast_function_clauses() {
    assert_not_supported("SELECT int4(DISTINCT a) FROM t", "int4()");
    assert_not_supported("SELECT text(a) OVER () FROM t", "text()");
    assert_not_supported("SELECT float8(a ORDER BY b) FROM t", "float8()");
    assert_translates("SELECT int4(a) FROM t");
}

#[test]
fn fail_closed_expression_collate() {
    assert_not_supported(
        "SELECT * FROM t ORDER BY name COLLATE \"en_US\"",
        "non-binary COLLATE",
    );
    assert_not_supported(
        "SELECT 'a' < 'B' COLLATE \"de-x-icu\"",
        "non-binary COLLATE",
    );
    assert_translates("SELECT relname COLLATE pg_catalog.default FROM pg_class");
    assert_translates("SELECT * FROM t ORDER BY name COLLATE \"C\"");
}

#[test]
fn generation_expression_without_a_known_type_is_not_supported() {
    let assert_rejected = |sql: &str, expected_sqlstate: &str| {
        let parsed = crate::parse(sql).unwrap();
        let err = PostgreSQLTranslator::new()
            .translate_with_prereqs(&parsed)
            .expect_err(sql);
        assert!(
            matches!(&err, ParseError::Sqlstate { sqlstate, .. } if *sqlstate == expected_sqlstate),
            "{sql}: got {err}"
        );
    };
    assert_rejected(
        "CREATE TABLE t (a text, c text GENERATED ALWAYS AS (upper(a) || 'x') STORED)",
        ERRCODE_FEATURE_NOT_SUPPORTED,
    );
    assert_rejected(
        "CREATE TABLE t (a int, c int GENERATED ALWAYS AS (COALESCE(a, 1) + 1) STORED)",
        ERRCODE_FEATURE_NOT_SUPPORTED,
    );
    assert_rejected(
        "ALTER TABLE t ADD COLUMN c int GENERATED ALWAYS AS (a + 1) STORED",
        ERRCODE_FEATURE_NOT_SUPPORTED,
    );
    assert_rejected(
            "CREATE TABLE t (ts timestamp, c text GENERATED ALWAYS AS ((ts + interval '1 day')::text) STORED)",
            ERRCODE_INVALID_OBJECT_DEFINITION,
        );
    assert_rejected(
            "CREATE TABLE t (a timestamptz, b timestamptz, c text GENERATED ALWAYS AS ((a - b)::text) STORED)",
            ERRCODE_INVALID_OBJECT_DEFINITION,
        );
    for sql in [
        "CREATE TABLE t (a int, b int, c int GENERATED ALWAYS AS ((a + b) + 1) STORED)",
        "CREATE TABLE t (a int, b int, c int GENERATED ALWAYS AS (a - (1 - b)) STORED)",
        "CREATE TABLE t (a text, b text, c text GENERATED ALWAYS AS (a || ' ' || b) STORED)",
        "CREATE TABLE t (a int, b int, d int, c int GENERATED ALWAYS AS (a * b - d) STORED)",
    ] {
        assert_translates(sql);
    }
}

#[test]
fn fail_closed_cast_type_modifiers() {
    assert_not_supported("SELECT now()::timestamp(0)", "a type modifier in a cast");
    assert_not_supported("SELECT 'a'::int4(3)[]", "a type modifier in a cast");
    assert_translates("SELECT '1.5'::numeric, 'a'::varchar, 1::int[], 'a'::varchar(3)[]");
    assert_translates("SELECT '1.239'::numeric(5, 2), CAST('abcdef' AS varchar(3)), 'a'::char(3)");
}

#[test]
fn fail_closed_current_timestamp_precision() {
    assert_not_supported("SELECT CURRENT_TIMESTAMP(3)", "fractional-second precision");
    assert_not_supported("SELECT LOCALTIME(6)", "fractional-second precision");
    // Precision 0 is refused too: PostgreSQL rounds to it and tursopg cannot.
    assert_not_supported("SELECT CURRENT_TIMESTAMP(0)", "fractional-second precision");
    assert_not_supported("SELECT LOCALTIMESTAMP(0)", "fractional-second precision");
    assert_translates("SELECT CURRENT_TIMESTAMP, LOCALTIMESTAMP");
}

#[test]
fn fail_closed_between_symmetric() {
    assert_not_supported("SELECT 5 BETWEEN SYMMETRIC 10 AND 1", "BETWEEN SYMMETRIC");
    assert_not_supported(
        "SELECT 5 NOT BETWEEN SYMMETRIC 10 AND 1",
        "BETWEEN SYMMETRIC",
    );
    assert_translates("SELECT 5 BETWEEN ASYMMETRIC 1 AND 10");
}

#[test]
fn fail_closed_schema_qualified_operators() {
    assert_not_supported("SELECT 1 OPERATOR(myschema.+) 2", "an operator qualified");
    assert_translates("SELECT 'a' OPERATOR(pg_catalog.~) '^a'");
}

#[test]
fn similar_to_escape() {
    assert_translates("SELECT 'a%' SIMILAR TO 'a#%' ESCAPE '#'");
    assert_translates("SELECT a SIMILAR TO b FROM t");
    assert_translates("SELECT 'abc' SIMILAR TO 'a%'");
    assert_eq!(
        similar_to_regex(r#"a#%#"b#"c\"#, "#").unwrap(),
        r#"^(?:a\%){1,1}?(b){1,1}(?:c\\)$"#
    );
    assert_eq!(similar_to_regex(r"a\%", "").unwrap(), r"^(?:a\\.*)$");
    assert!(similar_to_regex("a", "##").is_err());
    assert!(similar_to_regex(r#"#"a#"b#"c"#, "#").is_err());
}

#[test]
fn fail_closed_column_references() {
    // `t.*` is the row of t in an argument of a function that takes a row.
    assert_translates("SELECT to_json(t.*), to_jsonb(t.*), row_to_json(t.*) FROM t");
    assert_not_supported("SELECT count(t.*) FROM t", "table.* inside an expression");
    assert_not_supported(
        "SELECT to_json(g) FROM generate_series(1, 2) g(n)",
        "the name of a function in FROM as an argument of to_json()",
    );
    assert_not_supported(
        "SELECT (SELECT row_to_json(g.*)) FROM generate_series(1, 2) g",
        "the name of a function in FROM as an argument of row_to_json()",
    );
    assert_translates("SELECT to_json(g), to_json(h.*) FROM generate_series(1, 2) g, t h");
    assert_translates("SELECT to_json(g.*) FROM generate_series(1, 2) WITH ORDINALITY g");
    assert_not_supported("SELECT t.* IS NULL FROM t", "table.* inside an expression");
    assert_not_supported(
        "SELECT row_to_json(s.t.*) FROM s.t",
        "table.* inside an expression",
    );
    assert_not_supported("SELECT db.s.t.a FROM s.t", "cross-database");
    assert_translates("SELECT s.t.a, t.a, a FROM s.t");
}

#[test]
fn fail_closed_schema_qualified_table_star() {
    assert_not_supported("SELECT public.t.* FROM public.t", "schema.table.*");
    assert_translates("SELECT t.*, * FROM t");
}

#[test]
fn order_by_using_builtin_operators() {
    assert_translates("SELECT a FROM t ORDER BY a USING >");
    assert_translates("SELECT string_agg(a, ',' ORDER BY a USING <) FROM t");
    assert_translates("SELECT a FROM t ORDER BY a USING OPERATOR(pg_catalog.>)");
    assert_not_supported("SELECT a FROM t ORDER BY a USING <=", "USING operator");
}

#[test]
fn fail_closed_any_sublink_operators() {
    assert_not_supported("SELECT 1 > ANY (SELECT a FROM t)", "> ANY/SOME");
    assert_not_supported("SELECT 1 <> SOME (SELECT a FROM t)", "<> ANY/SOME");
    assert_translates("SELECT 1 = ANY (SELECT a FROM t)");
    assert_translates("SELECT 1 IN (SELECT a FROM t)");
    assert_translates("SELECT 1 NOT IN (SELECT a FROM t)");
}

#[test]
fn fail_closed_on_conflict_on_constraint() {
    assert_not_supported(
        "INSERT INTO t VALUES (1) ON CONFLICT ON CONSTRAINT t_pkey DO NOTHING",
        "ON CONSTRAINT",
    );
}

#[test]
fn fail_closed_on_conflict_targets() {
    assert_not_supported(
        "INSERT INTO t VALUES ('a') ON CONFLICT ((lower(a))) DO NOTHING",
        "an expression in an ON CONFLICT target",
    );
    assert_not_supported(
        "INSERT INTO t VALUES ('a') ON CONFLICT (a COLLATE \"en_US\") DO NOTHING",
        "COLLATE in an ON CONFLICT target",
    );
    assert_not_supported(
        "INSERT INTO t VALUES ('a') ON CONFLICT (a text_pattern_ops) DO NOTHING",
        "an operator class in an ON CONFLICT target",
    );
    assert_translates("INSERT INTO t VALUES ('a') ON CONFLICT (a) WHERE a > 'a' DO NOTHING");
}

#[test]
fn fail_closed_on_conflict_set_indirection() {
    assert_not_supported(
        "INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET a[1] = 5",
        "array element",
    );
    assert_translates("INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET a = excluded.a");
}

#[test]
fn fail_closed_create_sequence_options() {
    assert_not_supported("CREATE TEMP SEQUENCE s", "TEMPORARY SEQUENCE");
    assert_not_supported("CREATE SEQUENCE s OWNED BY t.id", "OWNED BY");
    assert_not_supported(
        "CREATE SEQUENCE s MAXVALUE 99999999999999999999",
        "MAXVALUE value",
    );
    assert_not_supported("CREATE SEQUENCE s CACHE 10", "CACHE 10");
    assert_not_supported("CREATE SEQUENCE s CACHE 9999999999", "CACHE 9999999999");
    assert_not_supported("CREATE SEQUENCE s CACHE 1.5", "CACHE value");
    assert_translates("CREATE SEQUENCE s OWNED BY NONE NO MINVALUE NO MAXVALUE CACHE 1");

    let parsed = crate::parse("CREATE SEQUENCE s AS integer START WITH 1").unwrap();
    let stmt = PostgreSQLTranslator::new().translate(&parsed).unwrap();
    let ast::Stmt::CreateSequence {
        max_value,
        min_value,
        ..
    } = stmt
    else {
        panic!("expected CREATE SEQUENCE, got {stmt:?}");
    };
    assert_eq!(max_value, Some(i32::MAX as i64));
    assert_eq!(min_value, None);
    let parsed = crate::parse("CREATE SEQUENCE s AS smallint INCREMENT BY -1").unwrap();
    let stmt = PostgreSQLTranslator::new().translate(&parsed).unwrap();
    let ast::Stmt::CreateSequence {
        max_value,
        min_value,
        ..
    } = stmt
    else {
        panic!("expected CREATE SEQUENCE, got {stmt:?}");
    };
    assert_eq!(min_value, Some(i16::MIN as i64));
    assert_eq!(max_value, None);
}

#[test]
fn fail_closed_schema_qualified_created_types() {
    assert_not_supported("CREATE DOMAIN s.d AS int", "schema-qualified type");
    assert_not_supported("CREATE TYPE s.mood AS ENUM ('a')", "schema-qualified type");
    assert_translates("CREATE DOMAIN public.d AS int");
    assert_translates("CREATE TYPE public.mood AS ENUM ('a')");
}

#[test]
fn fail_closed_domain_array() {
    assert_not_supported("CREATE DOMAIN d AS int[]", "array type");
    assert_not_supported("CREATE DOMAIN d AS text[][]", "array type");
}

#[test]
fn fail_closed_create_domain() {
    assert_not_supported("CREATE DOMAIN d AS varchar(5)", "a type modifier");
    assert_not_supported("CREATE DOMAIN d AS numeric(10, 2)", "a type modifier");
    assert_not_supported("CREATE DOMAIN d AS text COLLATE \"en_US\"", "COLLATE");
    assert_translates("CREATE DOMAIN d AS int NULL DEFAULT 1 CHECK (VALUE > 0)");
    assert_translates("CREATE DOMAIN d AS text COLLATE \"C\"");
}

#[test]
fn fail_closed_cross_database_references() {
    assert_not_supported("SELECT * FROM otherdb.public.t", "cross-database");
    assert_not_supported("INSERT INTO otherdb.public.t VALUES (1)", "cross-database");
    assert_not_supported("CREATE TABLE otherdb.public.t (a int)", "cross-database");
    assert_not_supported("CREATE INDEX i ON otherdb.public.t (a)", "cross-database");
}

#[test]
fn fail_closed_transaction_isolation_levels() {
    for (sql, needle) in [
        (
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            "ISOLATION LEVEL SERIALIZABLE",
        ),
        (
            "BEGIN ISOLATION LEVEL READ COMMITTED",
            "ISOLATION LEVEL READ COMMITTED",
        ),
        (
            "START TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
            "ISOLATION LEVEL READ UNCOMMITTED",
        ),
        ("START TRANSACTION DEFERRABLE", "DEFERRABLE"),
    ] {
        assert_not_supported(sql, needle);
    }
    assert_translates("BEGIN ISOLATION LEVEL REPEATABLE READ, READ WRITE, NOT DEFERRABLE");
    assert_translates("BEGIN");
}

#[test]
fn fail_closed_set_transaction_options() {
    for (sql, needle) in [
        (
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "SERIALIZABLE",
        ),
        (
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
            "READ COMMITTED",
        ),
        ("SET TRANSACTION DEFERRABLE", "DEFERRABLE"),
    ] {
        let err = check_set_transaction(&crate::parse(sql).unwrap())
            .expect_err(sql)
            .to_string();
        assert!(
            err.contains("not supported") && err.contains(needle),
            "{sql}: {err}"
        );
    }
    for sql in [
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY",
        "SET TRANSACTION READ WRITE, NOT DEFERRABLE",
    ] {
        assert!(
            check_set_transaction(&crate::parse(sql).unwrap()).unwrap(),
            "{sql}"
        );
    }
    assert!(!check_set_transaction(&crate::parse("SET search_path TO public").unwrap()).unwrap());
}

#[test]
fn grant_names_its_privileges_tables_and_roles() {
    let grant = |sql: &str| try_extract_grant(&crate::parse(sql).unwrap());

    assert_eq!(
        grant(
            "GRANT SELECT ON t, app.\"Docs\" TO alice, \"Bob\", PUBLIC, CURRENT_USER, SESSION_USER"
        )
        .unwrap(),
        Some(PgGrantStmt {
            revoke: false,
            privileges: vec![ast::Privilege::Select.into()],
            on_sequences: false,
            tables: PgGrantTables::Named(vec![
                ast::QualifiedName::single(exact_name("t")),
                ast::QualifiedName::fullname(exact_name("app"), exact_name("Docs")),
            ]),
            roles: vec![
                PgGrantee::Role("alice".to_string()),
                PgGrantee::Role("Bob".to_string()),
                PgGrantee::Public,
                PgGrantee::CurrentRole,
                PgGrantee::SessionUser,
            ],
        })
    );
    assert_eq!(
        grant("GRANT SELECT ON ALL TABLES IN SCHEMA public, app TO anon").unwrap(),
        Some(PgGrantStmt {
            revoke: false,
            privileges: vec![ast::Privilege::Select.into()],
            on_sequences: false,
            tables: PgGrantTables::AllInSchemas(vec!["public".to_string(), "app".to_string()]),
            roles: vec![PgGrantee::Role("anon".to_string())],
        })
    );
    assert_eq!(grant("SELECT 1").unwrap(), None);
    let privileges = |sql: &str| -> Vec<ast::Privilege> {
        grant(sql)
            .unwrap()
            .unwrap()
            .privileges
            .into_iter()
            .map(|privilege| {
                assert!(privilege.columns.is_empty());
                privilege.privilege
            })
            .collect()
    };
    assert_eq!(
        privileges("GRANT INSERT, update, DELETE, TRUNCATE ON t TO alice"),
        vec![
            ast::Privilege::Insert,
            ast::Privilege::Update,
            ast::Privilege::Delete,
            ast::Privilege::Truncate,
        ]
    );
    assert_eq!(
        privileges("GRANT REFERENCES, TRIGGER, MAINTAIN ON t TO alice"),
        vec![
            ast::Privilege::References,
            ast::Privilege::Trigger,
            ast::Privilege::Maintain,
        ]
    );
    for sql in [
        "GRANT ALL ON t TO alice",
        "GRANT ALL PRIVILEGES ON TABLE t TO alice",
    ] {
        assert_eq!(privileges(sql), vec![ast::Privilege::All], "{sql}");
    }
    let on_sequences = |sql: &str| grant(sql).unwrap().unwrap().on_sequences;
    assert!(!on_sequences("GRANT SELECT ON t TO alice"));
    assert_eq!(
        privileges("GRANT USAGE ON s TO alice"),
        vec![ast::Privilege::Usage]
    );
    assert!(on_sequences(
        "GRANT USAGE, SELECT, UPDATE ON SEQUENCE s TO alice"
    ));
    assert!(on_sequences(
        "GRANT ALL ON ALL SEQUENCES IN SCHEMA public TO alice"
    ));
    assert_eq!(
        privileges("GRANT USAGE, SELECT, UPDATE ON SEQUENCE s TO alice"),
        vec![
            ast::Privilege::Usage,
            ast::Privilege::Select,
            ast::Privilege::Update,
        ]
    );
}

#[test]
fn revoke_names_its_privileges_tables_and_roles() {
    let revoke = |sql: &str| try_extract_grant(&crate::parse(sql).unwrap()).unwrap();

    assert_eq!(
            revoke(
                "REVOKE SELECT, INSERT ON TABLE t, app.\"Docs\" FROM alice, PUBLIC, CURRENT_ROLE, SESSION_USER"
            ),
            Some(PgGrantStmt {
                revoke: true,
                privileges: vec![ast::Privilege::Select.into(), ast::Privilege::Insert.into()],
                on_sequences: false,
                tables: PgGrantTables::Named(vec![
                    ast::QualifiedName::single(exact_name("t")),
                    ast::QualifiedName::fullname(exact_name("app"), exact_name("Docs")),
                ]),
                roles: vec![
                    PgGrantee::Role("alice".to_string()),
                    PgGrantee::Public,
                    PgGrantee::CurrentRole,
                    PgGrantee::SessionUser,
                ],
            })
        );
    assert_eq!(
        revoke("REVOKE ALL ON ALL SEQUENCES IN SCHEMA public FROM anon"),
        Some(PgGrantStmt {
            revoke: true,
            privileges: vec![ast::Privilege::All.into()],
            on_sequences: true,
            tables: PgGrantTables::AllInSchemas(vec!["public".to_string()]),
            roles: vec![PgGrantee::Role("anon".to_string())],
        })
    );
    for sql in [
        "REVOKE SELECT ON t FROM alice RESTRICT",
        "REVOKE SELECT ON t FROM alice CASCADE",
    ] {
        assert_eq!(
            revoke(sql),
            revoke("REVOKE SELECT ON t FROM alice"),
            "{sql}"
        );
    }
}

#[test]
fn grant_on_schemas_names_its_privileges_and_schemas() {
    let grant = |sql: &str| try_extract_grant(&crate::parse(sql).unwrap()).unwrap();

    assert_eq!(
        grant("GRANT USAGE, CREATE ON SCHEMA auth, \"App\" TO PUBLIC, alice"),
        Some(PgGrantStmt {
            revoke: false,
            privileges: vec![ast::Privilege::Usage.into(), ast::Privilege::Create.into()],
            on_sequences: false,
            tables: PgGrantTables::Schemas(vec!["auth".to_string(), "App".to_string()]),
            roles: vec![PgGrantee::Public, PgGrantee::Role("alice".to_string())],
        })
    );
    assert_eq!(
        grant("REVOKE ALL PRIVILEGES ON SCHEMA auth FROM alice CASCADE"),
        Some(PgGrantStmt {
            revoke: true,
            privileges: vec![ast::Privilege::All.into()],
            on_sequences: false,
            tables: PgGrantTables::Schemas(vec!["auth".to_string()]),
            roles: vec![PgGrantee::Role("alice".to_string())],
        })
    );
}

#[test]
fn grant_select_names_catalog_tables_as_other_statements_do() {
    let grant = |sql: &str| try_extract_grant(&crate::parse(sql).unwrap()).unwrap();
    let names = |sql: &str| match grant(sql).unwrap().tables {
        PgGrantTables::Named(tables) => tables
            .into_iter()
            .map(|table| table.to_string())
            .collect::<Vec<_>>(),
        PgGrantTables::AllInSchemas(_) | PgGrantTables::Schemas(_) => {
            unreachable!("tables are named")
        }
    };

    assert_eq!(
        names("GRANT SELECT ON pg_class, pg_catalog.pg_roles, information_schema.schemata TO r"),
        vec![
            "main.pg_class",
            "main.pg_roles",
            "main.pg_information_schema_schemata"
        ]
    );
}

#[test]
fn grant_names_its_column_privileges() {
    let grant = |sql: &str| {
        try_extract_grant(&crate::parse(sql).unwrap())
            .unwrap()
            .unwrap()
    };
    let on_columns = |privilege, columns: &[&str]| ast::AccessPrivilege {
        privilege,
        columns: columns.iter().map(|column| exact_name(*column)).collect(),
    };

    let mixed = grant("GRANT SELECT (a, \"B\"), INSERT, UPDATE (c) ON t TO alice");
    assert!(!mixed.revoke);
    assert_eq!(
        mixed.privileges,
        vec![
            on_columns(ast::Privilege::Select, &["a", "B"]),
            ast::Privilege::Insert.into(),
            on_columns(ast::Privilege::Update, &["c"]),
        ]
    );

    let all = grant("REVOKE ALL (a) ON t FROM alice");
    assert!(all.revoke);
    assert_eq!(
        all.privileges,
        vec![on_columns(ast::Privilege::All, &["a"])]
    );

    // The frontend refuses a privilege that a column cannot have.
    assert_eq!(
        grant("GRANT DELETE (a) ON t TO alice").privileges,
        vec![on_columns(ast::Privilege::Delete, &["a"])]
    );
}

#[test]
fn grant_other_than_on_tables_columns_and_schemas_is_not_supported() {
    for (sql, message) in [
        (
            "GRANT SELECT (a) ON SEQUENCE s TO alice",
            "column privileges are only valid for relations",
        ),
        (
            "GRANT SELECT (a) ON ALL SEQUENCES IN SCHEMA public TO alice",
            "column privileges are only valid for relations",
        ),
        (
            "GRANT INSERT ON SEQUENCE s TO alice",
            "invalid privilege type INSERT for sequence",
        ),
        (
            "GRANT EXECUTE ON FUNCTION f() TO alice",
            "GRANT on objects other than tables, sequences and schemas is not supported",
        ),
        (
            "GRANT SELECT ON SCHEMA public TO alice",
            "invalid privilege type SELECT for schema",
        ),
        (
            "GRANT TEMPORARY ON SCHEMA public TO alice",
            "invalid privilege type TEMP for schema",
        ),
        (
            "GRANT USAGE (a) ON SCHEMA public TO alice",
            "column privileges are only valid for relations",
        ),
        (
            "GRANT USAGE ON SCHEMA public TO alice WITH GRANT OPTION",
            "GRANT ... WITH GRANT OPTION is not supported",
        ),
        (
            "GRANT SELECT ON t TO alice WITH GRANT OPTION",
            "GRANT ... WITH GRANT OPTION is not supported",
        ),
        (
            "GRANT SELECT ON t TO alice GRANTED BY postgres",
            "GRANT ... GRANTED BY is not supported",
        ),
        (
            "GRANT SELECT ON otherdb.public.t TO alice",
            "a cross-database reference is not supported",
        ),
        (
            "REVOKE GRANT OPTION FOR SELECT ON t FROM alice",
            "REVOKE GRANT OPTION FOR is not supported",
        ),
        (
            "REVOKE SELECT ON t FROM alice GRANTED BY postgres",
            "REVOKE ... GRANTED BY is not supported",
        ),
        (
            "REVOKE EXECUTE ON FUNCTION f() FROM alice",
            "REVOKE on objects other than tables, sequences and schemas is not supported",
        ),
        (
            "REVOKE GRANT OPTION FOR USAGE ON SCHEMA public FROM alice",
            "REVOKE GRANT OPTION FOR is not supported",
        ),
        (
            "REVOKE INSERT ON SEQUENCE s FROM alice",
            "invalid privilege type INSERT for sequence",
        ),
    ] {
        let error = try_extract_grant(&crate::parse(sql).unwrap()).unwrap_err();
        assert_eq!(error.to_string(), message, "{sql}");
    }
}

#[test]
fn grant_and_revoke_of_roles_name_the_roles_and_the_grantees() {
    let role = |name: &str| ast::Grantee::Role(ast::RoleSpec::Name(name.to_string()));
    for (sql, revoke, roles, grantees) in [
        (
            "GRANT admins TO alice",
            false,
            vec!["admins"],
            vec![role("alice")],
        ),
        (
            "GRANT admins, \"Readers\" TO alice, CURRENT_USER, SESSION_USER, PUBLIC",
            false,
            vec!["admins", "Readers"],
            vec![
                role("alice"),
                ast::Grantee::Role(ast::RoleSpec::CurrentRole),
                ast::Grantee::Role(ast::RoleSpec::SessionUser),
                ast::Grantee::Public,
            ],
        ),
        (
            "REVOKE admins FROM alice",
            true,
            vec!["admins"],
            vec![role("alice")],
        ),
        (
            "REVOKE admins FROM alice RESTRICT",
            true,
            vec!["admins"],
            vec![role("alice")],
        ),
    ] {
        let parsed = crate::parse(sql).unwrap();
        assert_eq!(try_extract_grant(&parsed).unwrap(), None, "{sql}");
        let translated = PostgreSQLTranslator::new().translate(&parsed).unwrap();
        assert_eq!(
            translated,
            ast::Stmt::Grant(ast::Grant {
                revoke,
                objects: ast::GrantObjects::Roles(roles.into_iter().map(str::to_string).collect()),
                grantees,
            }),
            "{sql}"
        );
    }
}

#[test]
fn grant_and_revoke_of_roles_refuse_options() {
    for (sql, message) in [
        (
            "GRANT admins TO alice WITH ADMIN OPTION",
            "GRANT ... WITH ADMIN OPTION is not supported",
        ),
        (
            "GRANT admins TO alice WITH ADMIN TRUE",
            "GRANT ... WITH ADMIN OPTION is not supported",
        ),
        (
            "GRANT admins TO alice WITH INHERIT FALSE",
            "GRANT ... WITH INHERIT is not supported",
        ),
        (
            "GRANT admins TO alice WITH SET TRUE",
            "GRANT ... WITH SET is not supported",
        ),
        (
            "GRANT admins TO alice GRANTED BY postgres",
            "GRANT ... GRANTED BY is not supported",
        ),
        (
            "REVOKE ADMIN OPTION FOR admins FROM alice",
            "REVOKE ADMIN OPTION FOR is not supported",
        ),
        (
            "REVOKE INHERIT OPTION FOR admins FROM alice",
            "REVOKE INHERIT OPTION FOR is not supported",
        ),
        (
            "REVOKE admins FROM alice GRANTED BY postgres",
            "REVOKE ... GRANTED BY is not supported",
        ),
        (
            "REVOKE admins FROM alice CASCADE",
            "REVOKE of role membership with CASCADE is not supported",
        ),
    ] {
        match PostgreSQLTranslator::new().translate(&crate::parse(sql).unwrap()) {
            Err(ParseError::Sqlstate {
                sqlstate,
                message: got,
                ..
            }) => {
                assert_eq!(sqlstate, ERRCODE_FEATURE_NOT_SUPPORTED, "{sql}");
                assert_eq!(got, message, "{sql}");
            }
            other => panic!("{sql}: {other:?}"),
        }
    }
}

#[test]
fn grant_of_a_role_with_columns_fails() {
    match PostgreSQLTranslator::new().translate(&crate::parse("GRANT admins (x) TO alice").unwrap())
    {
        Err(ParseError::Sqlstate {
            sqlstate, message, ..
        }) => {
            assert_eq!(sqlstate, ERRCODE_INVALID_GRANT_OPERATION);
            assert_eq!(
                message,
                "column names cannot be included in GRANT/REVOKE ROLE"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[cfg(feature = "test_assign")]
#[test]
fn create_trigger_with_test_assign_assigns_to_new() {
    let sql = "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW \
                   EXECUTE FUNCTION test_assign('b', 'new.a * 10', 'c', '1')";
    let stmt = PostgreSQLTranslator::new()
        .translate(&crate::parse(sql).unwrap())
        .unwrap();
    let ast::Stmt::CreateTrigger { commands, .. } = stmt else {
        panic!("expected CREATE TRIGGER, got {stmt:?}");
    };
    let commands: Vec<String> = commands.iter().map(ToString::to_string).collect();
    assert_eq!(
        commands,
        [
            "SELECT test_assign ('b', new.a * 10)",
            "SELECT test_assign ('c', 1)"
        ]
    );
}

#[cfg(feature = "test_assign")]
#[test]
fn create_trigger_with_test_assign_takes_the_update_event() {
    let event = |sql: &str| {
        let stmt = PostgreSQLTranslator::new()
            .translate(&crate::parse(sql).unwrap())
            .unwrap();
        let ast::Stmt::CreateTrigger { event, .. } = stmt else {
            panic!("expected CREATE TRIGGER, got {stmt:?}");
        };
        event
    };
    assert_eq!(
        event(
            "CREATE TRIGGER tr BEFORE UPDATE ON t FOR EACH ROW \
                 EXECUTE FUNCTION test_assign('b', '1')"
        ),
        ast::TriggerEvent::Update
    );
    assert_eq!(
        event(
            "CREATE TRIGGER tr BEFORE UPDATE OF a, c ON t FOR EACH ROW \
                 EXECUTE FUNCTION test_assign('b', '1')"
        ),
        ast::TriggerEvent::UpdateOf(vec![exact_name("a"), exact_name("c")])
    );
}

#[cfg(feature = "test_assign")]
#[test]
fn create_trigger_refuses_what_test_assign_does_not_do() {
    for sql in [
            "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b', '1')",
            "CREATE TRIGGER tr BEFORE DELETE ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b', '1')",
            "CREATE TRIGGER tr BEFORE INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b', '1')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH STATEMENT EXECUTE FUNCTION test_assign('b', '1')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW WHEN (new.a > 0) EXECUTE FUNCTION test_assign('b', '1')",
            "CREATE OR REPLACE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b', '1')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION other('b', '1')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION s.test_assign('b', '1')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION test_assign()",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b', '1, 2')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b', '1 FROM u')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b', '1 WHERE false')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b', '1 LIMIT 1')",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION test_assign('b', '1 UNION SELECT 2')",
        ] {
            let result = PostgreSQLTranslator::new().translate(&crate::parse(sql).unwrap());
            assert!(
                matches!(
                    result,
                    Err(ParseError::Sqlstate {
                        sqlstate: ERRCODE_FEATURE_NOT_SUPPORTED,
                        ..
                    })
                ),
                "{sql}: {result:?}"
            );
        }
}

#[test]
fn sequence_functions_take_the_name_of_a_regclass_cast() {
    let translate = |sql: &str| {
        let parsed = crate::parse(sql).unwrap();
        PostgreSQLTranslator::new()
            .translate(&parsed)
            .unwrap()
            .to_string()
    };
    for call in ["nextval", "currval"] {
        assert_eq!(
            translate(&format!("SELECT {call}('s'::regclass)")),
            translate(&format!("SELECT {call}('s')"))
        );
    }
    assert_eq!(
        translate("SELECT setval('s'::regclass, 5, false)"),
        translate("SELECT setval('s', 5, false)")
    );
    assert!(translate("SELECT pg_relation_size('t'::regclass)").contains("regclass"));
}

#[test]
fn function_name_with_a_schema_splits_into_the_schema_and_the_function() {
    let parsed = crate::parse("SELECT auth.uid()").unwrap();
    let translated = PostgreSQLTranslator::new().translate(&parsed).unwrap();
    assert!(translated.to_string().contains("auth.uid"), "{translated}");
    assert_eq!(
        split_function_name(&qualified_function_name("auth", "uid")),
        (Some("auth"), "uid")
    );
    assert_eq!(split_function_name("lower"), (None, "lower"));
}
