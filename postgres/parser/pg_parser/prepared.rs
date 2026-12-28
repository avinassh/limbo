//! `PREPARE`, `EXECUTE` and `DEALLOCATE` of SQL.
//!
//! A prepared statement is its query plus the parameter types that `PREPARE` declares.
//! Clients such as pg_dump send `PREPARE` and `EXECUTE` as statements. The caller decides
//! the types and converts each `EXECUTE` argument.

use std::sync::Arc;

use pg_ast::view::a_const::Val;
use pg_ast::view::NodeRef;
use pg_ast::{Ast, NodeId};
use turso_ast as ast;

use crate::errcodes::{
    ERRCODE_DUPLICATE_PSTATEMENT, ERRCODE_FEATURE_NOT_SUPPORTED,
    ERRCODE_INVALID_SQL_STATEMENT_NAME, ERRCODE_UNDEFINED_PARAMETER, ERRCODE_WINDOWING_ERROR,
};
use crate::translator::PostgreSQLTranslator;
use crate::{ParseError, ParseResult};

/// A prepared statement: its query, as pg-deparse prints it, and its parameter types.
#[derive(Debug, Clone)]
pub struct PgPrepareStmt {
    pub name: String,
    /// The types of `$1`, `$2`, ... as written. A higher parameter number has no type here.
    pub parameter_types: Vec<ast::Type>,
    pub query: String,
}

#[derive(Debug, Clone)]
pub struct PgExecuteStmt {
    pub name: String,
    pub args: Vec<ExecuteArgument>,
}

/// An argument of EXECUTE: an expression in a copy of the arena of the
/// statement, which the arguments of one statement share. The caller keeps
/// the arguments after the parse result is gone.
#[derive(Clone)]
pub struct ExecuteArgument {
    tree: Arc<Ast>,
    expr: NodeId,
}

impl ExecuteArgument {
    fn expr(&self) -> NodeRef<'_> {
        self.tree
            .view(self.expr)
            .expect("an EXECUTE argument is a node of its tree")
    }
}

impl std::fmt::Debug for ExecuteArgument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ExecuteArgument")
            .field(&self.expr())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct PgDeallocateStmt {
    /// The name of the statement, or `None` for `DEALLOCATE ALL`.
    pub name: Option<String>,
}

pub fn already_prepared(name: &str) -> ParseError {
    ParseError::sqlstate(
        ERRCODE_DUPLICATE_PSTATEMENT,
        format!("prepared statement \"{name}\" already exists"),
    )
}

pub fn not_prepared(name: &str) -> ParseError {
    ParseError::sqlstate(
        ERRCODE_INVALID_SQL_STATEMENT_NAME,
        format!("prepared statement \"{name}\" does not exist"),
    )
}

/// PostgreSQL's message and DETAIL when EXECUTE gives the wrong number of arguments.
pub fn wrong_argument_count(name: &str, expected: usize, given: usize) -> (String, String) {
    (
        format!("wrong number of parameters for prepared statement \"{name}\""),
        format!("Expected {expected} parameters but got {given}."),
    )
}

/// `PREPARE name [(type, ...)] AS query`.
pub fn try_extract_prepare(
    parse_result: &ParseResult,
) -> Result<Option<PgPrepareStmt>, ParseError> {
    let Some(NodeRef::PrepareStmt(stmt)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    let translator = PostgreSQLTranslator::new();
    let parameter_types = stmt
        .argtypes()
        .iter()
        .map(|node| match node {
            Some(NodeRef::TypeName(type_name)) => translator.translate_type_name(type_name),
            _ => Err(ParseError::internal_error(
                "a PREPARE parameter is not a type",
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let query = stmt
        .query()
        .ok_or_else(|| ParseError::internal_error("PREPARE has no query"))?;
    let query = pg_deparse::deparse_stmt(query.ast(), query.id()).map_err(|error| {
        ParseError::not_supported(format!("this statement in PREPARE: {error}"))
    })?;
    Ok(Some(PgPrepareStmt {
        name: stmt.name().unwrap_or_default().to_string(),
        parameter_types,
        query,
    }))
}

/// `EXECUTE name [(expression, ...)]`.
pub fn try_extract_execute(
    parse_result: &ParseResult,
) -> Result<Option<PgExecuteStmt>, ParseError> {
    let Some(NodeRef::ExecuteStmt(stmt)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    let tree = Arc::new(stmt.ast().clone());
    // The grammar gives EXECUTE a list of expressions, with no NULL in it.
    let args = stmt
        .params()
        .ids()
        .iter()
        .flatten()
        .map(|&expr| ExecuteArgument {
            tree: Arc::clone(&tree),
            expr,
        })
        .collect();
    Ok(Some(PgExecuteStmt {
        name: stmt.name().unwrap_or_default().to_string(),
        args,
    }))
}

/// Refuses an EXECUTE argument with a subquery, a parameter or a window function, with
/// PostgreSQL's errors. Returns the called function names, for the caller to check.
///
/// The walk is depth first and goes through every field of each node, so it meets the
/// nodes in the order in which PostgreSQL's transformExpr raises these errors. pg_query's
/// walk, which the copy of this function for pg_query uses, is breadth first and does not
/// look into some nodes, such as the elements of `ARRAY[...]`.
pub fn check_execute_arguments(args: &[ExecuteArgument]) -> Result<Vec<String>, ParseError> {
    let mut functions = Vec::new();
    for arg in args {
        for node in arg.expr().descendants() {
            match node {
                NodeRef::SubLink(_) => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        "cannot use subquery in EXECUTE parameter",
                    ));
                }
                NodeRef::ParamRef(param) => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_UNDEFINED_PARAMETER,
                        format!("there is no parameter ${}", param.number()),
                    ));
                }
                NodeRef::FuncCall(call) if call.over().is_some() => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_WINDOWING_ERROR,
                        "window functions are not allowed in EXECUTE parameters",
                    ));
                }
                NodeRef::FuncCall(call) => {
                    if let Some(Some(NodeRef::String(name))) = call.funcname().last() {
                        functions.push(name.sval().to_string());
                    }
                }
                _ => {}
            }
        }
    }
    Ok(functions)
}

/// Whether an EXECUTE argument has type unknown: a string constant or NULL.
pub fn argument_is_unknown(arg: &ExecuteArgument) -> bool {
    matches!(
        arg.expr(),
        NodeRef::AConst(constant) if constant.isnull() || matches!(constant.val(), Some(Val::Sval(_)))
    )
}

/// Returns `SELECT (arg1), (arg2), ...`, one row with the value of each argument. With
/// `types`, each value is cast to the type at the same position.
pub fn arguments_query(
    args: &[ExecuteArgument],
    types: Option<&[String]>,
) -> Result<String, ParseError> {
    let columns = args
        .iter()
        .enumerate()
        .map(|(index, arg)| {
            let expr = crate::policy_condition::deparse_expr(arg.expr())?;
            Ok(match types {
                Some(types) => format!("CAST(({expr}) AS {})", types[index]),
                None => format!("({expr})"),
            })
        })
        .collect::<Result<Vec<_>, ParseError>>()?;
    Ok(format!("SELECT {}", columns.join(", ")))
}

/// `DEALLOCATE [PREPARE] name` and `DEALLOCATE [PREPARE] ALL`.
pub(crate) fn try_extract_deallocate(parse_result: &ParseResult) -> Option<PgDeallocateStmt> {
    let NodeRef::DeallocateStmt(stmt) = crate::first_statement(parse_result)? else {
        return None;
    };
    Some(PgDeallocateStmt {
        name: (!stmt.isall()).then(|| stmt.name().unwrap_or_default().to_string()),
    })
}
