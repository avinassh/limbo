//! `PREPARE`, `EXECUTE` and `DEALLOCATE` of SQL.
//!
//! A prepared statement is its query with the types of its parameters.
//! `EXECUTE` binds each constant argument, cast to the type that `PREPARE`
//! gave, to the parameter of the query. A client that sends `PREPARE` as a
//! statement of its own, such as pg_dump, is the reason for this: a driver
//! uses the extended query protocol instead.

use pg_ast::view::a_const::Val;
use pg_ast::view::{NodeRef, View};
use pg_ast::AConst;
use pg_grammar_tables::active::tok;

use crate::type_name::written_type_name;
use crate::{ParseError, ParseResult};
use turso_pg_catalog::errcodes::{
    ERRCODE_DUPLICATE_PSTATEMENT, ERRCODE_INVALID_SQL_STATEMENT_NAME, ERRCODE_SYNTAX_ERROR,
};

/// A prepared statement: its query, as the PREPARE statement writes it, and how many
/// parameters it has. Each parameter is an oid.
#[derive(Debug, Clone)]
pub struct PgPrepareStmt {
    pub name: String,
    pub parameter_count: usize,
    pub query: String,
}

#[derive(Debug, Clone)]
pub struct PgExecuteStmt {
    pub name: String,
    /// The text of each argument, which is a constant: `None` for NULL.
    pub args: Vec<Option<String>>,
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

pub fn wrong_argument_count(name: &str) -> ParseError {
    ParseError::sqlstate(
        ERRCODE_SYNTAX_ERROR,
        format!("wrong number of parameters for prepared statement \"{name}\""),
    )
}

/// `PREPARE name [(type, ...)] AS query`. The types of the parameters must
/// be written: PostgreSQL infers a type that is left out, and this does not.
///
/// FIXME(pg-catalog): Only `oid` is accepted, because the query is compiled
/// without the types of its parameters, and each parameter is written as a
/// cast to `oid` in the kept query. Typed parameters in the compiled query,
/// with the input function of the type to read an argument, replace this
/// limit.
pub(crate) fn try_extract_prepare(
    parse_result: &ParseResult,
) -> Result<Option<PgPrepareStmt>, ParseError> {
    let Some(NodeRef::PrepareStmt(stmt)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    for node in stmt.argtypes() {
        let Some(NodeRef::TypeName(type_name)) = node else {
            return Err(ParseError::internal_error(
                "a PREPARE parameter is not a type",
            ));
        };
        let written = written_type_name(type_name).ok_or_else(|| {
            ParseError::not_supported("PREPARE with a parameter of this type, only oid")
        })?;
        let is_oid = written.name == "oid"
            && written
                .schema
                .as_deref()
                .is_none_or(|schema| schema == "pg_catalog")
            && written.modifiers.is_empty()
            && written.array_dimensions == 0;
        if !is_oid {
            return Err(ParseError::not_supported(format!(
                "PREPARE with a parameter of type {}, only oid",
                written.qualified_name()
            )));
        }
    }
    let parameter_count = stmt.argtypes().len();
    if stmt.query().is_none() {
        return Err(ParseError::internal_error("PREPARE has no query"));
    }
    let query = prepared_query(parse_result)?;
    let mut parameters = parameters_of(&query)?;
    if parameters
        .iter()
        .any(|(_, _, number)| *number as usize > parameter_count)
    {
        return Err(ParseError::not_supported(
            "PREPARE with a parameter whose type is not written",
        ));
    }
    parameters.sort_by_key(|(start, ..)| std::cmp::Reverse(*start));
    let mut query = query;
    for (_, end, _) in parameters {
        query.insert_str(end, "::pg_catalog.oid");
    }
    Ok(Some(PgPrepareStmt {
        name: stmt.name().unwrap_or_default().to_string(),
        parameter_count,
        query,
    }))
}

/// `EXECUTE name [(constant, ...)]`.
pub fn try_extract_execute(
    parse_result: &ParseResult,
) -> Result<Option<PgExecuteStmt>, ParseError> {
    let Some(NodeRef::ExecuteStmt(stmt)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    let args = stmt
        .params()
        .iter()
        .map(constant_text)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(PgExecuteStmt {
        name: stmt.name().unwrap_or_default().to_string(),
        args,
    }))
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

/// The query of the PREPARE statement that `parse_result` holds, as its
/// source writes it: the statement after the first `AS` outside brackets
/// (gram.y `PrepareStmt`), up to the end of the PREPARE statement.
/// pg_query deparses the query's tree instead; this parser keeps the text.
fn prepared_query(parse_result: &ParseResult) -> Result<String, ParseError> {
    let no_query = || ParseError::internal_error("PREPARE has no query");
    let raw = parse_result.statements().next().ok_or_else(no_query)?;
    let tokens = crate::statement_tokens(raw)?;
    let after_as = crate::outside_brackets(&tokens, |token| token.code == tok::AS)
        .and_then(|at| tokens.get(at + 1))
        .ok_or_else(no_query)?;
    let last = tokens.last().ok_or_else(no_query)?;
    parse_result
        .source()
        .get(after_as.start as usize..last.end as usize)
        .map(str::to_string)
        .ok_or_else(no_query)
}

/// The byte span and the number of each parameter in `query`. The scanner
/// finds every one, also in a part of the statement that the nodes of the
/// parse tree do not list, such as the rows of a VALUES list.
fn parameters_of(query: &str) -> Result<Vec<(usize, usize, i32)>, ParseError> {
    let scan = crate::scan(query)?;
    scan.tokens()
        .iter()
        .filter(|token| token.code == tok::PARAM)
        .map(|token| {
            let (start, end) = (token.start as usize, token.end as usize);
            query
                .get(start + 1..end)
                .and_then(|digits| digits.parse::<i32>().ok())
                .map(|number| (start, end, number))
                .ok_or_else(|| ParseError::internal_error("a parameter is not $ and a number"))
        })
        .collect()
}

/// The text of a string or a number that is a constant of `EXECUTE`, which
/// may be signed, and `None` for NULL.
fn constant_text(node: Option<NodeRef<'_>>) -> Result<Option<String>, ParseError> {
    let not_constant =
        || ParseError::not_supported("EXECUTE with a parameter that is not a constant");
    match node {
        Some(NodeRef::AConst(constant)) => text_of(constant),
        Some(NodeRef::AExpr(expr)) if expr.lexpr().is_none() => {
            let sign = match expr.name().first().flatten() {
                Some(NodeRef::String(sign)) if matches!(sign.sval(), "-" | "+") => sign.sval(),
                _ => return Err(not_constant()),
            };
            match expr.rexpr() {
                Some(NodeRef::AConst(constant)) => {
                    Ok(text_of(constant)?.map(|text| format!("{sign}{text}")))
                }
                _ => Err(not_constant()),
            }
        }
        _ => Err(not_constant()),
    }
}

fn text_of(constant: View<'_, AConst>) -> Result<Option<String>, ParseError> {
    match (constant.isnull(), constant.val()) {
        (true, _) | (_, None) => Ok(None),
        (_, Some(Val::Sval(text))) => Ok(Some(text.to_string())),
        (_, Some(Val::Ival(number))) => Ok(Some(number.to_string())),
        (_, Some(Val::Fval(number))) => Ok(Some(number.to_string())),
        (_, Some(Val::Boolval(_) | Val::Bsval(_))) => Err(ParseError::not_supported(
            "EXECUTE with a boolean or a bit string argument",
        )),
    }
}
