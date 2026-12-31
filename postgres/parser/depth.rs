//! The limit on the depth of a parse tree, and the error for a statement that
//! nests too deeply for it.

use crate::pg_query;
use crate::ParseError;

/// The deepest nesting of Protobuf messages in the parse tree of a SQL
/// statement that libpg_query writes. `PG_QUERY_SQL_ENCODE_MAX_DEPTH` in
/// `pg_query/libpg_query/src/pg_query_internal.h` is the same limit, and the
/// two must stay equal.
pub(crate) const SQL_TREE_MAX_DEPTH: u32 = 640;

/// The message of libpg_query for a parse tree deeper than
/// [SQL_TREE_MAX_DEPTH].
const TREE_TOO_DEEP: &str = "parse tree is nested too deeply to serialize to protobuf";

/// The error for `error` if it says that the statement nests too deeply.
pub(crate) fn depth_error(error: &pg_query::Error) -> Option<ParseError> {
    match error {
        // libpg_query checks the stack as PostgreSQL does, with the same message.
        pg_query::Error::Parse(message) | pg_query::Error::Split(message)
            if message == turso_ast::stack::LIMIT_EXCEEDED || message == TREE_TOO_DEEP =>
        {
            Some(stack_depth_limit())
        }
        // Bison's "memory exhausted" is not a depth error: PostgreSQL gives it
        // the SQLSTATE of a syntax error.
        _ => None,
    }
}

/// PostgreSQL's error for a statement that needs more stack than it has.
pub(crate) fn stack_depth_limit() -> ParseError {
    ParseError::sqlstate(
        crate::errcodes::ERRCODE_STATEMENT_TOO_COMPLEX,
        turso_ast::stack::LIMIT_EXCEEDED,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain of `arms` SELECTs joined with UNION ALL. pg_query nests the
    /// chain to the left: the tree has `arms + 7` messages on its deepest
    /// path, from the RawStmt to the Integer of the first `SELECT 1`.
    fn union_all(arms: u32) -> String {
        vec!["SELECT 1"; arms as usize].join(" UNION ALL ")
    }

    /// Fails if the limit in libpg_query is not [SQL_TREE_MAX_DEPTH], for
    /// example after a new copy of libpg_query loses the change. upb accepts
    /// a path of `limit - 1` messages under the root message.
    #[test]
    fn libpg_query_refuses_a_tree_deeper_than_the_limit() {
        let parse = |arms| pg_query::parse(&union_all(arms), pg_query::ParserOptions::DEFAULT);
        let too_deep = pg_query::Error::Parse(TREE_TOO_DEEP.to_string());
        let deepest = SQL_TREE_MAX_DEPTH - 1 - 7;
        let error = parse(deepest + 1).unwrap_err();
        assert_eq!(error, too_deep);
        assert!(matches!(
            depth_error(&error),
            Some(ParseError::Sqlstate {
                sqlstate: "54001",
                ..
            })
        ));
        assert_ne!(parse(deepest).err(), Some(too_deep), "{deepest} arms");
    }
}
