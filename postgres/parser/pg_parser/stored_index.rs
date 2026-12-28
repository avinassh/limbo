//! The stored text of an index with an expression key or a predicate: its PostgreSQL
//! `CREATE INDEX` statement, with core's names of the index and its table, such as
//! `__turso_ns2200_t`.

use pg_ast::view::{ListRef, NodeRef, View};
use pg_ast::{Ast, Id, IndexStmt, RangeVar};
use pg_lexer::Token;

use crate::policy_condition::for_each_node;
use crate::stored_table::{deparse_with_long_names, push_name, rename_it};
use crate::translator::{bare_table_name, built, on_keyword_of_create_index};
use crate::{name_at, names, parse, quote_identifier, ParseError, ParseResult};

/// `sql`, one CREATE INDEX statement, with the index named `index` and the table named
/// `table` with no schema. The rest of `sql` stays as it was.
pub fn name_stored_index(sql: &str, index: &str, table: &str) -> Result<String, ParseError> {
    let parsed = parse(sql)?;
    let statement = index_statement(&parsed, sql)?;
    let name = index_name_token(sql, statement)?;
    // The table comes after the index name, so changing it does not move the index name.
    let sql = name_at(sql, relation_location(statement)?, table)?;
    Ok(format!(
        "{}{}{}",
        &sql[..name.start as usize],
        quote_identifier(index),
        &sql[name.end as usize..]
    ))
}

/// Parses the stored text of an index, without truncating core's names in it.
pub fn parse_stored_index(sql: &str) -> Result<ParseResult, ParseError> {
    let mut parsed = parse(sql)?;
    let statement = index_statement(&parsed, sql)?;
    let name = index_name_token(sql, statement)?;
    let (index, relation) = (statement.id(), statement.relation().map(View::id));
    let has_mangled_name = statement.idxname().is_some_and(names::is_mangled_name);
    let tree = parsed.ast_mut();
    if let Some(relation) = relation {
        crate::restore_engine_name(sql, tree, relation)?;
    }
    // The parse tree gives no place for the name of the index.
    if has_mangled_name {
        let name = turso_ast::Name::from_string(&sql[name.start as usize..name.end as usize]);
        let name = push_name(tree, name.as_str())?;
        tree.get_mut(index).idxname = Some(name);
    }
    Ok(parsed)
}

/// The column names of a stored index, as PostgreSQL chooses them
/// ([crate::translator::index_column_names]).
pub fn stored_index_column_names(sql: &str) -> Result<Vec<String>, ParseError> {
    let parsed = parse(sql)?;
    Ok(crate::translator::index_column_names(index_statement(
        &parsed, sql,
    )?))
}

/// The stored index text after the table `from` is renamed to `to`. None when the index is
/// on another table. The index keeps its name, as in PostgreSQL.
pub fn rename_table_in_stored_index(
    stored: &str,
    from: &str,
    to: &str,
) -> Result<Option<String>, ParseError> {
    let (mut tree, index) = stored_index(stored)?;
    let statement = built(&tree, index)?;
    let Some(relation) = table_named(statement, from) else {
        return Ok(None);
    };
    let relation = relation.id();
    let mut tables = Vec::new();
    for_each_column_ref(statement, &mut |fields| {
        if let [.., Some(table), _column] = fields.ids() {
            tables.push(*table);
        }
    })?;
    let name = push_name(&mut tree, to)?;
    tree.get_mut(relation).relname = Some(name);
    // An expression can qualify a column with the old table name: `t.a`.
    let (from, to) = (bare_table_name(from), bare_table_name(to));
    for table in tables {
        rename_it(&mut tree, table, from, to)?;
    }
    print_index(&tree, index).map(Some)
}

/// The stored index text after column `from` of `table` is renamed to `to`. None when
/// `stored` does not name the column.
pub fn rename_column_in_stored_index(
    stored: &str,
    table: &str,
    from: &str,
    to: &str,
) -> Result<Option<String>, ParseError> {
    let (mut tree, index) = stored_index(stored)?;
    if table_named(built(&tree, index)?, table).is_none() {
        return Ok(None);
    }
    // The checks read this copy, and the changes go to `tree`.
    let before = tree.clone();
    let statement = built(&before, index)?;
    for key in statement.index_params().iter().flatten() {
        if let NodeRef::IndexElem(key) = key {
            if key.name().unwrap_or_default() == from {
                let name = push_name(&mut tree, to)?;
                tree.get_mut(key.id()).name = Some(name);
            }
        }
    }
    // An index expression reads no other table, so each column is of this table.
    let mut columns = Vec::new();
    for_each_column_ref(statement, &mut |fields| {
        columns.extend(fields.ids().last().copied().flatten());
    })?;
    for column in columns {
        rename_it(&mut tree, column, from, to)?;
    }
    (!pg_ast::walk::equal_exact(&before, index.node(), &tree, index.node()))
        .then(|| print_index(&tree, index))
        .transpose()
}

/// The table of `index`, when core's name for it is `name`.
fn table_named<'a>(index: View<'a, IndexStmt>, name: &str) -> Option<View<'a, RangeVar>> {
    index.relation().filter(|relation| {
        relation.schemaname().unwrap_or_default().is_empty()
            && relation.relname().unwrap_or_default() == name
    })
}

/// Calls `visit` with the name parts of each column ref in an expression key or the
/// predicate. Refuses an unknown node, because a name in it would not be renamed.
fn for_each_column_ref<'a>(
    index: View<'a, IndexStmt>,
    visit: &mut impl FnMut(ListRef<'a>),
) -> Result<(), ParseError> {
    let keys = index.index_params().iter().filter_map(|key| match key {
        Some(NodeRef::IndexElem(key)) => key.expr(),
        _ => None,
    });
    for expression in keys.chain(index.where_clause()) {
        for_each_node(expression, &mut |node| {
            if let NodeRef::ColumnRef(column) = node {
                visit(column.fields());
            }
        })?;
    }
    Ok(())
}

/// Parses the stored text of an index as its `CREATE INDEX` statement. The tree is a copy
/// of the arena of the parse, which the caller can change.
fn stored_index(stored: &str) -> Result<(Ast, Id<IndexStmt>), ParseError> {
    let parsed = parse_stored_index(stored)?;
    match crate::first_statement(&parsed) {
        Some(NodeRef::IndexStmt(index)) => Ok((index.ast().clone(), index.id())),
        _ => unreachable!("parse_stored_index gives one CREATE INDEX statement"),
    }
}

fn print_index(tree: &Ast, index: Id<IndexStmt>) -> Result<String, ParseError> {
    deparse_with_long_names(tree, index.node(), |error| {
        ParseError::not_supported(format!("this index definition: {error}"))
    })
}

/// The one CREATE INDEX statement of `parsed`.
fn index_statement<'a>(
    parsed: &'a ParseResult,
    sql: &str,
) -> Result<View<'a, IndexStmt>, ParseError> {
    let statements: Vec<_> = parsed.statements().collect();
    match statements.as_slice() {
        [raw] => match raw.stmt() {
            Some(NodeRef::IndexStmt(statement)) => Some(statement),
            _ => None,
        },
        _ => None,
    }
    .ok_or_else(|| {
        ParseError::internal_error(format!(
            "the text of an index is not one CREATE INDEX statement: {sql}"
        ))
    })
}

fn relation_location(statement: View<'_, IndexStmt>) -> Result<usize, ParseError> {
    statement
        .relation()
        .and_then(|relation| usize::try_from(relation.location()).ok())
        .ok_or_else(|| ParseError::internal_error("CREATE INDEX without the place of its table"))
}

/// The token of the index name: the token before the `ON` of the table.
fn index_name_token(sql: &str, statement: View<'_, IndexStmt>) -> Result<Token, ParseError> {
    if statement.idxname().unwrap_or_default().is_empty() {
        return Err(ParseError::internal_error(
            "the stored text of an index has the name of the index",
        ));
    }
    // PostgreSQL's scanner gives no comments, so the token before ON is the name.
    let scan = crate::scan(sql)?;
    let tokens = scan.tokens();
    let on = on_keyword_of_create_index(tokens, relation_location(statement)?);
    Ok(tokens[on - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A core name longer than the 63 bytes that pg_query keeps of an identifier.
    fn long_name(name: &str) -> String {
        format!("__turso_ns2200_{name}_{}", "x".repeat(60))
    }

    #[test]
    fn the_stored_text_has_the_engine_names_and_the_rest_of_the_statement() {
        for (sql, stored) in [
            (
                "CREATE INDEX i ON t ((a + b))",
                "CREATE INDEX __turso_ns2200_i ON __turso_ns2200_t ((a + b))",
            ),
            (
                "create unique index concurrently if not exists \"My I\" on app.t (a) where b > 1;",
                "create unique index concurrently if not exists __turso_ns2200_i on __turso_ns2200_t (a) where b > 1;",
            ),
            (
                "CREATE INDEX i ON ONLY public.t USING btree (lower(\"on\"))",
                "CREATE INDEX __turso_ns2200_i ON ONLY __turso_ns2200_t USING btree (lower(\"on\"))",
            ),
        ] {
            assert_eq!(
                name_stored_index(sql, "__turso_ns2200_i", "__turso_ns2200_t").unwrap(),
                stored
            );
        }
    }

    #[test]
    fn text_that_is_not_one_named_index_statement_is_an_error() {
        for sql in [
            "CREATE TABLE t (a int)",
            "CREATE INDEX ON t (a)",
            "CREATE INDEX i ON t (a); CREATE INDEX j ON t (a)",
        ] {
            assert!(name_stored_index(sql, "i", "t").is_err(), "{sql}");
            assert!(parse_stored_index(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn rename_of_a_table_changes_the_table_and_the_names_before_its_columns() {
        let stored = "CREATE INDEX IF NOT EXISTS __turso_ns2200_i ON __turso_ns2200_t \
                      ((t.a + public.t.b), c) WHERE t.a > 0 AND u.a IS NULL";
        assert_eq!(
            rename_table_in_stored_index(stored, "__turso_ns2200_t", "__turso_ns2200_t2")
                .unwrap()
                .unwrap(),
            "CREATE INDEX IF NOT EXISTS __turso_ns2200_i ON __turso_ns2200_t2 \
             ((t2.a + public.t2.b), c) WHERE t2.a > 0 AND u.a IS NULL"
        );
        assert_eq!(
            rename_table_in_stored_index(stored, "__turso_ns2200_u", "__turso_ns2200_v").unwrap(),
            None
        );
    }

    #[test]
    fn rename_of_a_column_changes_keys_and_expressions_of_its_table_only() {
        let stored = "CREATE UNIQUE INDEX __turso_ns2200_i ON __turso_ns2200_t \
                      (a, lower(t.a::text), (b + 1) DESC) WHERE a IS NOT NULL";
        assert_eq!(
            rename_column_in_stored_index(stored, "__turso_ns2200_t", "a", "n")
                .unwrap()
                .unwrap(),
            "CREATE UNIQUE INDEX __turso_ns2200_i ON __turso_ns2200_t \
             (n, (lower(t.n::text)), (b + 1) DESC) WHERE n IS NOT NULL"
        );
        for (table, column) in [("__turso_ns2200_t", "z"), ("__turso_ns2200_u", "a")] {
            assert_eq!(
                rename_column_in_stored_index(stored, table, column, "n").unwrap(),
                None
            );
        }
    }

    #[test]
    fn rename_keeps_a_long_engine_name_whole() {
        let (index, table, renamed) = (long_name("i"), long_name("t"), long_name("u"));
        let stored = name_stored_index("CREATE INDEX i ON t ((a + 1))", &index, &table).unwrap();
        let stored = rename_table_in_stored_index(&stored, &table, &renamed)
            .unwrap()
            .unwrap();
        let stored = rename_column_in_stored_index(&stored, &renamed, "a", "n")
            .unwrap()
            .unwrap();
        assert_eq!(
            stored,
            format!("CREATE INDEX {index} ON {renamed} ((n + 1))")
        );
        let (tree, index_statement) = stored_index(&stored).unwrap();
        assert_eq!(
            View::new(&tree, index_statement).unwrap().idxname(),
            Some(index.as_str())
        );
    }

    #[test]
    fn rename_refuses_an_expression_that_the_walk_does_not_know() {
        let stored =
            "CREATE INDEX __turso_ns2200_i ON __turso_ns2200_t ((xmlelement(name a, a) IS NULL))";
        let error =
            rename_column_in_stored_index(stored, "__turso_ns2200_t", "a", "n").unwrap_err();
        assert!(
            matches!(
                error,
                ParseError::Sqlstate {
                    sqlstate: crate::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_long_engine_name_is_read_whole() {
        let (index, table) = (long_name("i"), long_name("t"));
        let stored =
            name_stored_index("CREATE INDEX i ON t ((a + 1)) WHERE a > 0", &index, &table).unwrap();
        let parsed = parse_stored_index(&stored).unwrap();
        let statement = index_statement(&parsed, &stored).unwrap();
        assert_eq!(statement.idxname(), Some(index.as_str()));
        assert_eq!(
            statement.relation().unwrap().relname(),
            Some(table.as_str())
        );
    }

    #[test]
    fn a_long_engine_name_is_printed_whole() {
        let (index, table) = (long_name("i"), long_name("t"));
        let stored =
            name_stored_index("CREATE INDEX i ON t ((a + 1)) WHERE a > 0", &index, &table).unwrap();
        assert_eq!(
            rename_column_in_stored_index(&stored, &table, "a", "n")
                .unwrap()
                .unwrap(),
            format!("CREATE INDEX {index} ON {table} ((n + 1)) WHERE n > 0")
        );
    }

    /// The token before ON is the name of the index. A comment there is no token.
    #[test]
    fn a_comment_before_on_is_not_the_name_of_the_index() {
        let (index, table) = (long_name("i"), long_name("t"));
        let stored = name_stored_index("CREATE INDEX i /* c */ ON t (a)", &index, &table).unwrap();
        let parsed = parse_stored_index(&stored).unwrap();
        let statement = index_statement(&parsed, &stored).unwrap();
        assert_eq!(statement.idxname(), Some(index.as_str()));
    }
}
