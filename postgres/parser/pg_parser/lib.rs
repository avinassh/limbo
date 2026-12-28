//! What lib.rs does with pg_query's trees and tokens, done with
//! turso-pg-parser's (the feature `pg_parser`, PG_PARSER_PORT.md).
//!
//! Each function keeps the name, the signature and the doc of the one it
//! ports in lib.rs, which is compiled without the feature. The trees are
//! read through `pg_ast::view`: a `NodeRef` where pg_query has a `NodeEnum`
//! or a `NodeRef`, a `View<T>` where it has a protobuf struct, `Option<&str>`
//! where the protobuf writes NULL as `""`, and C's enums where it has `i32`.

use std::convert::Infallible;
use std::fmt;

use pg_ast::view::{a_const::Val, ListRef, NodeRef, View};
use pg_ast::{AlterTableType, Ast, ConstrType, Id, ObjectType, RangeVar, TypeName};
use pg_grammar_tables::active::tok;
use pg_grammar_tables::TokenCode;
use pg_lexer::keywords::KeywordCategory;
use pg_lexer::{LexConfig, PgError, Scan, Token};
use pg_parser::{ParseOptions, ParseOutput, Statements};

use crate::{
    names, sequence_name_text, stored_table, translator, ForeignKeyTable, NamedTypeConstant,
    ParseError, RegConstant, RegKind, StatementTarget, StringArgument,
};

const LPAREN: TokenCode = b'(' as TokenCode;
const RPAREN: TokenCode = b')' as TokenCode;
const DOT: TokenCode = b'.' as TokenCode;

/// The deepest tree, as [`ParseOutput::max_depth`] counts it (nodes and
/// non-empty lists), that [`parse`] gives to the rest of turso. The
/// translator and several helpers recurse once for each level of a tree,
/// and tursopg runs each statement on a thread with a 2 MiB stack.
///
/// 100 keeps every tree that pg_query gives. Its protobuf decoder takes at
/// most 100 nested messages, two for each node, so pg_query fails on
/// `SELECT 1+(1+(...))` from 47 levels on (depth 53 here), on 47 nested
/// function calls, `NOT`s, `coalesce`s or arrays (depth 99; the deepest it
/// takes, at 46 levels, is 97), on 16 nested scalar subqueries (depth 69)
/// and on 24 nested `CASE`s (depth 77). PG_PARSER_PORT.md, "The depth
/// limit", shows that the deepest statement of each such form that this
/// limit lets through runs on that stack.
const MAX_TREE_DEPTH: usize = 100;

/// A parsed SQL string: turso-pg-parser's tree, which owns its own copy
/// of the source, and the notices the parser raised.
pub struct ParseResult {
    output: ParseOutput,
}

impl ParseResult {
    /// The statements, in order, as views of their `RawStmt`s: each has
    /// its tree (`stmt()`), and its span and text in the source.
    pub fn statements(&self) -> Statements<'_> {
        self.output.statements()
    }

    /// The source the statements were parsed from, up to its first NUL.
    pub fn source(&self) -> &str {
        self.output.ast.source()
    }

    /// The parse itself: the arena of the tree and the statement list.
    pub fn output(&self) -> &ParseOutput {
        &self.output
    }

    /// The arena of the tree, to change: a parse function puts back the engine names
    /// that the parse truncated.
    pub(crate) fn ast_mut(&mut self) -> &mut Ast {
        &mut self.output.ast
    }
}

impl fmt::Debug for ParseResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParseResult")
            .field("source", &self.source())
            .field("statements", &self.statements())
            .finish()
    }
}

/// Parse a PostgreSQL SQL statement using turso-pg-parser
pub fn parse(sql: &str) -> Result<ParseResult, ParseError> {
    let output = pg_parser::parse(sql, &ParseOptions::default())
        .map_err(|failure| parse_error(failure.error))?;
    // FIXME(pg-parse-tree): PostgreSQL takes a statement that nests more deeply. A translator
    // that does not recurse for each level of the tree would let tursopg take it too. The
    // error is the one that the pg_query path gives when prost refuses the tree.
    if output.max_depth() > MAX_TREE_DEPTH {
        return Err(ParseError::sqlstate(
            crate::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
            "statement nests more deeply than the parser of tursopg accepts",
        ));
    }
    Ok(ParseResult { output })
}

/// Parses a CREATE TABLE or ALTER TABLE statement, but does not truncate the
/// engine names of its relations. The statement is the stored text of a table,
/// or a statement with foreign keys that name their tables by engine name.
pub fn parse_stored_table(sql: &str) -> Result<ParseResult, ParseError> {
    let mut parsed = parse(sql)?;
    let mut relations = Vec::new();
    for raw in parsed.statements() {
        let Some(node) = raw.stmt() else {
            continue;
        };
        if let NodeRef::CreateStmt(create) = node {
            relations.extend(create.relation().map(View::id));
        }
        // A session writes an engine name at each table that
        // `foreign_key_tables` finds. The same walk finds the names here.
        let Ok(()) = visit_foreign_key_tables(node, &mut |table| {
            relations.push(table.id());
            Ok::<(), Infallible>(())
        });
    }
    for relation in relations {
        restore_engine_name(sql, &mut parsed.output.ast, relation)?;
    }
    Ok(parsed)
}

/// Puts back the engine name of `relation` from `sql` if the parser
/// truncated it.
pub(crate) fn restore_engine_name(
    sql: &str,
    ast: &mut Ast,
    relation: Id<RangeVar>,
) -> Result<(), ParseError> {
    let Some(view) = View::new(ast, relation) else {
        return Ok(());
    };
    // Namespace prefixes are added after PostgreSQL has checked the user
    // name. Applying its identifier limit again can sever table/index and
    // foreign-key references when loading a schema.
    if view.schemaname().is_none()
        && view.relname().is_some_and(names::is_mangled_name)
        && view.location() >= 0
    {
        let start = view.location() as usize;
        let end = qualified_name_end(sql, start)?;
        let name = turso_ast::Name::from_string(&sql[start..end]);
        let name = ast
            .strs_mut()
            .push(name.as_str())
            .map_err(|_| ParseError::internal_error("out of memory for names"))?;
        ast.get_mut(relation).relname = Some(name);
    }
    Ok(())
}

/// The error for SQL that turso-pg-parser refuses: PostgreSQL's error, with
/// its SQLSTATE, message and hint.
fn parse_error(error: PgError) -> ParseError {
    ParseError::Sqlstate {
        sqlstate: static_sqlstate(error.sqlstate.as_str()),
        message: error.message,
        hint: error.hint,
    }
}

/// `sqlstate` as a `&'static str`, as `ParseError::Sqlstate` holds it: one
/// of the SQLSTATEs that PostgreSQL's raw parser raises (gram.y, scan.l,
/// parser.c, scansup.c and the helpers they call), else `internal_error`.
fn static_sqlstate(sqlstate: &str) -> &'static str {
    use crate::errcodes::*;
    const RAISED: [&str; 16] = [
        ERRCODE_SYNTAX_ERROR,
        ERRCODE_FEATURE_NOT_SUPPORTED,
        ERRCODE_INVALID_ESCAPE_SEQUENCE,
        ERRCODE_CHARACTER_NOT_IN_REPERTOIRE,
        ERRCODE_UNTRANSLATABLE_CHARACTER,
        ERRCODE_NAME_TOO_LONG,
        ERRCODE_INVALID_PARAMETER_VALUE,
        ERRCODE_DUPLICATE_OBJECT,
        ERRCODE_RESERVED_NAME,
        ERRCODE_WINDOWING_ERROR,
        ERRCODE_UNDEFINED_OBJECT,
        ERRCODE_WRONG_OBJECT_TYPE,
        ERRCODE_OUT_OF_MEMORY,
        ERRCODE_PROGRAM_LIMIT_EXCEEDED,
        ERRCODE_STATEMENT_TOO_COMPLEX,
        ERRCODE_NONSTANDARD_USE_OF_ESCAPE_CHARACTER,
    ];
    RAISED
        .into_iter()
        .find(|raised| *raised == sqlstate)
        .unwrap_or(ERRCODE_INTERNAL_ERROR)
}

/// Whether the first statement in `parsed` sends rows to the client.
pub fn returns_rows(parsed: &ParseResult) -> bool {
    match first_statement(parsed) {
        Some(NodeRef::SelectStmt(select)) => select.into_clause().is_none(),
        Some(NodeRef::InsertStmt(insert)) => insert
            .returning_clause()
            .is_some_and(|clause| !clause.exprs().is_empty()),
        Some(NodeRef::UpdateStmt(update)) => update
            .returning_clause()
            .is_some_and(|clause| !clause.exprs().is_empty()),
        Some(NodeRef::DeleteStmt(delete)) => delete
            .returning_clause()
            .is_some_and(|clause| !clause.exprs().is_empty()),
        Some(NodeRef::MergeStmt(merge)) => merge
            .returning_clause()
            .is_some_and(|clause| !clause.exprs().is_empty()),
        Some(NodeRef::ExplainStmt(_) | NodeRef::VariableShowStmt(_)) => true,
        _ => false,
    }
}

/// The tree of the first statement in `parsed`.
pub(crate) fn first_statement(parsed: &ParseResult) -> Option<NodeRef<'_>> {
    parsed.statements().next()?.stmt()
}

/// The byte offset in the source at which each statement of `parsed`
/// starts, in order.
pub fn statement_starts(parsed: &ParseResult) -> Vec<usize> {
    parsed
        .statements()
        .map(|stmt| usize::try_from(stmt.stmt_location()).unwrap_or(0))
        .collect()
}

/// Split a multi-statement SQL string into individual statements.
/// Returns the individual statement strings (without trailing semicolons).
///
/// The parser knows that the semicolons in the BEGIN ATOMIC body of CREATE
/// FUNCTION do not end the statement. Text with a syntax error is an error,
/// because PostgreSQL runs none of the statements in it.
pub fn split_statements(sql: &str) -> Result<Vec<String>, ParseError> {
    let output = pg_parser::parse(sql, &ParseOptions::default())
        .map_err(|failure| parse_error(failure.error))?;
    Ok(output
        .statements()
        .filter_map(|stmt| stmt.text())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .collect())
}

/// The unqualified type names (byte offset and name) of a CREATE TABLE, ALTER TABLE, CREATE
/// POLICY, CREATE INDEX or CREATE DOMAIN statement. These statements store their text. Empty for
/// other statements.
pub fn unqualified_type_names_of_table_statement(
    parse_result: &ParseResult,
) -> Vec<(usize, String)> {
    let mut statements = parse_result.statements();
    let (Some(raw), None) = (statements.next(), statements.next()) else {
        return Vec::new();
    };
    let Some(
        statement @ (NodeRef::CreateStmt(_)
        | NodeRef::AlterTableStmt(_)
        | NodeRef::CreatePolicyStmt(_)
        | NodeRef::IndexStmt(_)
        | NodeRef::CreateDomainStmt(_)),
    ) = raw.stmt()
    else {
        return Vec::new();
    };
    // Every TypeName of the statement, at any depth. pg_query's walk does not
    // reach every node, so lib.rs walks the serde tree instead. The walk here
    // reaches every node, and a node that two parents share twice, so each
    // name is kept once.
    let mut names: Vec<(usize, String)> = statement
        .descendants()
        .filter_map(|node| match node {
            NodeRef::TypeName(type_name) => unqualified_type_name(type_name),
            _ => None,
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// The location and name of a `TypeName` with one name.
fn unqualified_type_name(type_name: View<'_, TypeName>) -> Option<(usize, String)> {
    let names = type_name.names();
    let (1, Some(Some(NodeRef::String(name)))) = (names.len(), names.first()) else {
        return None;
    };
    let location = usize::try_from(type_name.location()).ok()?;
    Some((location, name.sval().to_string()))
}

/// `sql`, a CREATE TABLE statement, with its serial or identity column
/// `column` written out with its sequence `sequence`, the parts of the name the stored
/// text gives it. A serial column becomes what `serial` stands for: the
/// integer type, NOT NULL and a DEFAULT of `nextval` of `sequence`. An
/// identity column keeps its kind and gets a `SEQUENCE NAME` option. A table
/// is loaded from its stored text, so the text has to name the sequence when
/// the sequence is not named `<table>_<column>_seq`.
pub fn write_out_serial_column(
    sql: &str,
    column: &str,
    sequence: &[&str],
) -> Result<String, ParseError> {
    let parse_result = parse(sql)?;
    let Some(NodeRef::CreateStmt(create)) = first_statement(&parse_result) else {
        return Err(ParseError::internal_error("not a CREATE TABLE statement"));
    };
    let col_def = create
        .table_elts()
        .iter()
        .find_map(|element| match element {
            Some(NodeRef::ColumnDef(col_def)) if col_def.colname() == Some(column) => Some(col_def),
            _ => None,
        })
        .ok_or_else(|| ParseError::internal_error(format!("no column \"{column}\"")))?;
    let identity = col_def
        .constraints()
        .iter()
        .find_map(|constraint| match constraint {
            Some(NodeRef::Constraint(constraint))
                if constraint.contype() == ConstrType::ConstrIdentity =>
            {
                Some(constraint)
            }
            _ => None,
        });
    if let Some(identity) = identity {
        let kind = if identity.generated_when() == b'a' {
            "ALWAYS"
        } else {
            "BY DEFAULT"
        };
        let start = identity.location() as usize;
        let end = identity_constraint_end(sql, start)?;
        let name = sequence_name_text(sequence);
        return Ok(format!(
            "{}GENERATED {kind} AS IDENTITY (SEQUENCE NAME {name}){}",
            &sql[..start],
            &sql[end..]
        ));
    }
    let type_name = col_def
        .type_name()
        .ok_or_else(|| ParseError::internal_error(format!("column \"{column}\" has no type")))?;
    let type_word = type_name
        .names()
        .last()
        .flatten()
        .and_then(|name| match name {
            NodeRef::String(word) => Some(word.sval().to_lowercase()),
            _ => None,
        });
    let integer_type = match type_word.as_deref() {
        Some("serial" | "serial4") => "integer",
        Some("bigserial" | "serial8") => "bigint",
        Some("smallserial" | "serial2") => "smallint",
        _ => {
            return Err(ParseError::internal_error(format!(
                "column \"{column}\" is not a serial or identity column"
            )))
        }
    };
    let location = type_name.location() as usize;
    let end = qualified_name_end(sql, location)?;
    let sequence = sequence_name_text(sequence).replace('\'', "''");
    Ok(format!(
        "{}{integer_type} NOT NULL DEFAULT nextval('{sequence}'){}",
        &sql[..location],
        &sql[end..]
    ))
}

/// `sql`, a CREATE TABLE statement, with its table named `name` and no
/// schema, as the text that the schema stores. A UNIQUE constraint that repeats the
/// PRIMARY KEY is dropped.
pub fn name_create_table(sql: &str, name: &str) -> Result<String, ParseError> {
    let parse_result = parse(sql)?;
    let Some(NodeRef::CreateStmt(create)) = first_statement(&parse_result) else {
        return Err(ParseError::internal_error(
            "the text of a table is not a CREATE TABLE statement",
        ));
    };
    let relation = create
        .relation()
        .ok_or_else(|| ParseError::internal_error("CREATE TABLE without the name of a table"))?;
    // The changes go to a copy of the arena: the parse may only be read.
    let mut tree = create.ast().clone();
    let merged = stored_table::merge_unique_with_primary_key(&mut tree, create.id())?;
    if !merged {
        return crate::name_at(sql, relation.location() as usize, name);
    }
    let name = tree
        .strs_mut()
        .push(name)
        .map_err(|_| ParseError::internal_error("out of memory for names"))?;
    let relation = tree.get_mut(relation.id());
    relation.catalogname = None;
    relation.schemaname = None;
    relation.relname = Some(name);
    stored_table::print_create_table(&tree, create.id())
}

/// The schema, if the statement names one, and the name of a relation.
fn schema_and_name(relation: View<'_, RangeVar>) -> (Option<String>, String) {
    (
        relation.schemaname().map(str::to_string),
        relation.relname().unwrap_or_default().to_string(),
    )
}

/// The schema, if the statement names one, and the name of the table that
/// a CREATE TABLE statement creates.
pub fn create_table_name(parse_result: &ParseResult) -> Option<(Option<String>, String)> {
    let Some(NodeRef::CreateStmt(create)) = first_statement(parse_result) else {
        return None;
    };
    Some(schema_and_name(create.relation()?))
}

/// What the statement creates or alters, when PostgreSQL checks the current
/// role for it before it resolves the types, tables and functions that the
/// statement names. None for other statements. None for CREATE TABLE IF NOT
/// EXISTS, which core checks for
/// [`crate::translator::create_table_if_not_exists_name`], and for CREATE
/// TEMPORARY TABLE, which the translation refuses.
pub fn statement_target(parse_result: &ParseResult) -> Option<StatementTarget> {
    let table = |relation: Option<View<'_, RangeVar>>| {
        let (schema, name) = schema_and_name(relation?);
        Some(StatementTarget::Table(schema, name))
    };
    // The schema of a name that is written as `schema.name`.
    let schema_of_name = |name: ListRef<'_>| match name.len() {
        2 => match name.first().flatten() {
            Some(NodeRef::String(schema)) => Some(schema.sval().to_string()),
            _ => None,
        },
        _ => None,
    };
    match first_statement(parse_result)? {
        NodeRef::CreateStmt(create) => {
            let relation = create.relation()?;
            if create.if_not_exists() || relation.relpersistence() == b't' {
                return None;
            }
            Some(StatementTarget::CreatedIn(
                relation.schemaname().map(str::to_string),
            ))
        }
        NodeRef::CreateFunctionStmt(function) => Some(StatementTarget::FunctionCreatedIn(
            schema_of_name(function.funcname()),
        )),
        // The translation refuses ALTER TABLE IF EXISTS.
        NodeRef::AlterTableStmt(alter)
            if alter.objtype() == ObjectType::ObjectTable && !alter.missing_ok() =>
        {
            table(alter.relation())
        }
        NodeRef::IndexStmt(index) => table(index.relation()),
        NodeRef::CreatePolicyStmt(policy) => table(policy.table()),
        _ => None,
    }
}

/// The schema, if the statement names one, the table, the column and the new type of
/// `ALTER TABLE t ALTER COLUMN c TYPE type`. None for other statements, and when the
/// translator cannot write the type.
pub fn altered_column_type(
    parse_result: &ParseResult,
) -> Option<(Option<String>, String, String, turso_ast::Type)> {
    let NodeRef::AlterTableStmt(alter) = first_statement(parse_result)? else {
        return None;
    };
    let relation = alter.relation()?;
    let Some(NodeRef::AlterTableCmd(cmd)) = alter.cmds().first()? else {
        return None;
    };
    if cmd.subtype() != AlterTableType::AtAlterColumnType {
        return None;
    }
    let Some(NodeRef::ColumnDef(column)) = cmd.def() else {
        return None;
    };
    let type_name = translator::PostgreSQLTranslator::new()
        .translate_type_name(column.type_name()?)
        .ok()?;
    let (schema, table) = schema_and_name(relation);
    Some((
        schema,
        table,
        cmd.name().unwrap_or_default().to_string(),
        type_name,
    ))
}

/// The schema, if the statement names one, and name of the table being
/// altered, when the statement is `ALTER TABLE t ADD COLUMN` or `ALTER TABLE
/// t ADD CONSTRAINT`. Returns None for all other statements.
pub fn alter_table_add_table(parse_result: &ParseResult) -> Option<(Option<String>, String)> {
    let NodeRef::AlterTableStmt(alter) = first_statement(parse_result)? else {
        return None;
    };
    let relation = alter.relation()?;
    let Some(NodeRef::AlterTableCmd(cmd)) = alter.cmds().first()? else {
        return None;
    };
    if !matches!(
        cmd.subtype(),
        AlterTableType::AtAddColumn | AlterTableType::AtAddConstraint
    ) {
        return None;
    }
    Some(schema_and_name(relation))
}

/// Returns the (schema, table) of a positional VALUES INSERT (no explicit column list).
/// Returns None for any other statement, for INSERT with a column list, or for DEFAULT VALUES.
pub fn positional_insert_table(parse_result: &ParseResult) -> Option<(Option<String>, String)> {
    let NodeRef::InsertStmt(insert) = first_statement(parse_result)? else {
        return None;
    };
    if !insert.cols().is_empty() || insert.select_stmt().is_none() {
        return None;
    }
    Some(schema_and_name(insert.relation()?))
}

/// The relations that the FROM list of an UPDATE, or the USING list of a
/// DELETE, joins with the target: the schema each name has, if any, and the
/// name itself, in the order they are written. It leaves out a relation that
/// only a subquery or a CTE names.
pub fn write_from_relations(parse_result: &ParseResult) -> Vec<(Option<String>, String)> {
    let mut relations = Vec::new();
    let list = match first_statement(parse_result) {
        Some(NodeRef::UpdateStmt(update)) => update.from_clause(),
        Some(NodeRef::DeleteStmt(delete)) => delete.using_clause(),
        _ => return relations,
    };
    // The joins of the list, left before right, with an explicit stack:
    // a chain of joins is as deep as it is long.
    let mut pending: Vec<NodeRef<'_>> = list.iter().flatten().collect();
    pending.reverse();
    while let Some(node) = pending.pop() {
        match node {
            NodeRef::RangeVar(relation) => relations.push(schema_and_name(relation)),
            NodeRef::JoinExpr(join) => {
                pending.extend(join.rarg());
                pending.extend(join.larg());
            }
            _ => {}
        }
    }
    relations
}

/// The tables that the foreign keys of a CREATE TABLE or ALTER TABLE
/// statement refer to, in the order they are written. This function does not
/// change `parse_result`. It takes it as mutable only to keep the signature
/// of the function it ports, whose walk `parse_stored_table` shares.
pub fn foreign_key_tables(parse_result: &mut ParseResult) -> Vec<ForeignKeyTable> {
    let mut tables = Vec::new();
    for stmt in parse_result.statements() {
        if let Some(node) = stmt.stmt() {
            let Ok(()) = visit_foreign_key_tables(node, &mut |table| {
                tables.push(ForeignKeyTable {
                    location: table.location() as usize,
                    schema: table.schemaname().map(str::to_string),
                    name: table.relname().unwrap_or_default().to_string(),
                });
                Ok::<(), Infallible>(())
            });
        }
    }
    tables.sort_by_key(|table| table.location);
    tables
}

/// Calls `visit` for the table of each foreign key in `node`. This function is
/// the only list of the nodes that can hold a foreign key. `foreign_key_tables`
/// and `parse_stored_table` must find the same tables, else a long parent name
/// stays truncated and a foreign key can refer to the wrong table.
fn visit_foreign_key_tables<'a, E>(
    node: NodeRef<'a>,
    visit: &mut impl FnMut(View<'a, RangeVar>) -> Result<(), E>,
) -> Result<(), E> {
    // A statement, then its commands or elements, then their constraints:
    // never more than four levels, but walked with a stack all the same.
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        let children = match node {
            NodeRef::CreateStmt(create) => create.table_elts(),
            NodeRef::AlterTableStmt(alter) => alter.cmds(),
            NodeRef::AlterTableCmd(cmd) => {
                pending.extend(cmd.def());
                continue;
            }
            NodeRef::ColumnDef(column) => column.constraints(),
            NodeRef::Constraint(constraint) => {
                if let Some(table) = constraint.pktable() {
                    visit(table)?;
                }
                continue;
            }
            _ => continue,
        };
        let first = pending.len();
        pending.extend(children.iter().flatten());
        pending[first..].reverse();
    }
    Ok(())
}

/// The string constants that a statement stores with the type regclass or
/// regtype,
/// in the order they are written. PostgreSQL reads such a constant as an oid
/// when it analyzes the statement, so a view, a default, a check or an index
/// keeps the oid and not the name. Other statements are not stored, and give
/// no constants.
pub fn reg_constants_to_resolve(parse_result: &ParseResult) -> Vec<RegConstant> {
    let mut stored = StoredExpressions::default();
    for stmt in parse_result.statements() {
        if let Some(node) = stmt.stmt() {
            collect_stored_expressions(node, &mut stored);
        }
    }
    let nodes = stored
        .expressions
        .iter()
        .flat_map(|expression| expression.descendants());
    let mut constants: Vec<RegConstant> = nodes
        .filter_map(reg_constant)
        .chain(stored.defaults)
        .collect();
    constants.sort_by_key(|constant| constant.location);
    constants
}

/// The string constant arguments of the function calls in the stored expressions of a
/// CREATE TABLE, ALTER TABLE, CREATE POLICY, CREATE INDEX or CREATE DOMAIN statement. None for
/// others.
pub fn string_arguments_of_table_statement(parse_result: &ParseResult) -> Vec<StringArgument> {
    let mut stored = StoredExpressions::default();
    for stmt in parse_result.statements() {
        if let Some(
            node @ (NodeRef::CreateStmt(_)
            | NodeRef::AlterTableStmt(_)
            | NodeRef::CreatePolicyStmt(_)
            | NodeRef::IndexStmt(_)
            | NodeRef::CreateDomainStmt(_)),
        ) = stmt.stmt()
        {
            collect_stored_expressions(node, &mut stored);
        }
    }
    let mut arguments = Vec::new();
    for node in stored
        .expressions
        .iter()
        .flat_map(|expression| expression.descendants())
    {
        let NodeRef::FuncCall(call) = node else {
            continue;
        };
        let function: Vec<String> = call
            .funcname()
            .iter()
            .filter_map(|name| match name {
                Some(NodeRef::String(name)) => Some(name.sval().to_string()),
                _ => None,
            })
            .collect();
        let args = call.args();
        for (position, argument) in args.iter().enumerate() {
            let Some(NodeRef::AConst(constant)) = argument else {
                continue;
            };
            let Some(Val::Sval(text)) = constant.val() else {
                continue;
            };
            let Ok(location) = usize::try_from(constant.location()) else {
                continue;
            };
            arguments.push(StringArgument {
                function: function.clone(),
                arguments: args.len(),
                position,
                location,
                text: text.to_string(),
            });
        }
    }
    arguments
}

/// What a statement stores: its expressions, and the string defaults of regclass columns
/// and of other columns.
#[derive(Default)]
struct StoredExpressions<'a> {
    expressions: Vec<NodeRef<'a>>,
    defaults: Vec<RegConstant>,
    other_defaults: Vec<NamedTypeConstant>,
}

/// The stored string constants of a type other than regclass or regtype, in written order.
pub fn named_type_constants(parse_result: &ParseResult) -> Vec<NamedTypeConstant> {
    let mut stored = StoredExpressions::default();
    for stmt in parse_result.statements() {
        if let Some(node) = stmt.stmt() {
            collect_stored_expressions(node, &mut stored);
        }
    }
    let casts = stored
        .expressions
        .iter()
        .flat_map(|expression| expression.descendants())
        .filter_map(|node| {
            let NodeRef::TypeCast(cast) = node else {
                return None;
            };
            let type_name = cast.type_name()?;
            if reg_kind(type_name).is_some() {
                return None;
            }
            named_type_constant(type_name, cast.arg()?)
        });
    let mut constants: Vec<NamedTypeConstant> = casts.chain(stored.other_defaults).collect();
    constants.sort_by_key(|constant| constant.location);
    constants
}

/// `node` when it is a string constant, read as `type_name`. None for a name with `%TYPE`.
fn named_type_constant(
    type_name: View<'_, TypeName>,
    node: NodeRef<'_>,
) -> Option<NamedTypeConstant> {
    if type_name.pct_type() {
        return None;
    }
    let NodeRef::AConst(constant) = node else {
        return None;
    };
    let Some(Val::Sval(_)) = constant.val() else {
        return None;
    };
    let mut text = type_name
        .names()
        .iter()
        .map(|name| match name {
            Some(NodeRef::String(name)) => {
                Some(format!("\"{}\"", name.sval().replace('"', "\"\"")))
            }
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?
        .join(".");
    text.push_str(&"[]".repeat(type_name.array_bounds().len()));
    Some(NamedTypeConstant {
        type_name: text,
        location: usize::try_from(constant.location()).ok()?,
    })
}

/// The expressions that `node`, a statement or a part of one, stores.
fn collect_stored_expressions<'a>(node: NodeRef<'a>, stored: &mut StoredExpressions<'a>) {
    // A statement, its elements or commands and their constraints: a few
    // levels at most, walked with a stack in the order they are written.
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        let mut children = |list: ListRef<'a>| {
            let first = pending.len();
            pending.extend(list.iter().flatten());
            pending[first..].reverse();
        };
        match node {
            NodeRef::ViewStmt(_) | NodeRef::IndexStmt(_) => stored.expressions.push(node),
            // pg_query's walk does not go into the conditions of a policy,
            // so the port keeps them apart too.
            NodeRef::CreatePolicyStmt(policy) => {
                stored
                    .expressions
                    .extend(policy_conditions(policy.qual(), policy.with_check()));
            }
            NodeRef::AlterPolicyStmt(policy) => {
                stored
                    .expressions
                    .extend(policy_conditions(policy.qual(), policy.with_check()));
            }
            NodeRef::CreateTableAsStmt(create) => {
                if create.objtype() == ObjectType::ObjectMatview {
                    stored.expressions.push(node);
                }
            }
            NodeRef::CreateStmt(create) => children(create.table_elts()),
            NodeRef::AlterTableStmt(alter) => children(alter.cmds()),
            NodeRef::AlterTableCmd(cmd) => pending.extend(cmd.def()),
            NodeRef::ColumnDef(column) => {
                collect_default_constants(column.type_name(), column.constraints(), stored);
                children(column.constraints());
            }
            NodeRef::CreateDomainStmt(domain) => {
                collect_default_constants(domain.type_name(), domain.constraints(), stored);
                children(domain.constraints());
            }
            NodeRef::Constraint(constraint) => {
                stored.expressions.extend(constraint.raw_expr());
            }
            _ => {}
        }
    }
}

/// The USING and WITH CHECK conditions of a policy, where it has them.
fn policy_conditions<'a>(
    qual: Option<NodeRef<'a>>,
    with_check: Option<NodeRef<'a>>,
) -> impl Iterator<Item = NodeRef<'a>> {
    [qual, with_check].into_iter().flatten()
}

/// The string constants that `constraints` give as defaults of a column of `type_name`.
fn collect_default_constants(
    type_name: Option<View<'_, TypeName>>,
    constraints: ListRef<'_>,
    stored: &mut StoredExpressions,
) {
    let Some(type_name) = type_name else {
        return;
    };
    for constraint in constraints.iter().flatten() {
        let NodeRef::Constraint(constraint) = constraint else {
            continue;
        };
        if constraint.contype() == ConstrType::ConstrDefault {
            let Some(default) = constraint.raw_expr() else {
                continue;
            };
            match reg_kind(type_name) {
                Some(kind) => stored.defaults.extend(string_constant(default, kind)),
                None => stored
                    .other_defaults
                    .extend(named_type_constant(type_name, default)),
            }
        }
    }
}

fn reg_kind(type_name: View<'_, TypeName>) -> Option<RegKind> {
    let names: Vec<&str> = type_name
        .names()
        .iter()
        .filter_map(|name| match name {
            Some(NodeRef::String(name)) => Some(name.sval()),
            _ => None,
        })
        .collect();
    match names.as_slice() {
        ["regclass"] | ["pg_catalog", "regclass"] => Some(RegKind::Class),
        ["regtype"] | ["pg_catalog", "regtype"] => Some(RegKind::Type),
        _ => None,
    }
}

fn string_constant(node: NodeRef<'_>, kind: RegKind) -> Option<RegConstant> {
    let NodeRef::AConst(constant) = node else {
        return None;
    };
    let Some(Val::Sval(text)) = constant.val() else {
        return None;
    };
    Some(RegConstant {
        kind,
        location: usize::try_from(constant.location()).ok()?,
        text: text.to_string(),
    })
}

/// The constant of `node` when it is a string constant cast to regclass or
/// regtype.
fn reg_constant(node: NodeRef<'_>) -> Option<RegConstant> {
    let NodeRef::TypeCast(cast) = node else {
        return None;
    };
    let kind = reg_kind(cast.type_name()?)?;
    string_constant(cast.arg()?, kind)
}

/// `sql` scanned with PostgreSQL's default settings: every token of the
/// input, without the comments, which are not tokens.
pub(crate) fn scan(sql: &str) -> Result<Scan<'_>, ParseError> {
    pg_lexer::scan(sql, LexConfig::default()).map_err(|failure| parse_error(failure.error))
}

/// The tokens of `scan` from the first that starts at or after `location`.
fn tokens_from<'s>(scan: &'s Scan<'_>, location: usize) -> impl Iterator<Item = &'s Token> {
    scan.tokens()
        .iter()
        .skip_while(move |token| (token.start as usize) < location)
}

/// `sql` with the string constant that starts at byte offset `location`
/// replaced by the constant `text`.
pub fn replace_string_constant(
    sql: &str,
    location: usize,
    text: &str,
) -> Result<String, ParseError> {
    let scan = scan(sql)?;
    let mut tokens = tokens_from(&scan, location).peekable();
    let first = tokens
        .next()
        .filter(|token| {
            token.start as usize == location
                && (token.code == tok::SCONST || token.code == tok::USCONST)
        })
        .ok_or_else(|| ParseError::internal_error("no string constant at the location"))?;
    let mut end = first.end as usize;
    // U&'...' UESCAPE '!' is one constant: the escape character is part of it.
    if first.code == tok::USCONST && tokens.next_if(|token| token.code == tok::UESCAPE).is_some() {
        let escape = tokens
            .next_if(|token| token.code == tok::SCONST)
            .ok_or_else(|| ParseError::internal_error("UESCAPE has no character"))?;
        end = escape.end as usize;
    }
    Ok(format!(
        "{}'{}'{}",
        &sql[..location],
        text.replace('\'', "''"),
        &sql[end..]
    ))
}

/// The byte offset just past the identity constraint that starts at byte
/// offset `location` of `sql`, with the options in parentheses after it.
fn identity_constraint_end(sql: &str, location: usize) -> Result<usize, ParseError> {
    let scan = scan(sql)?;
    let mut tokens = tokens_from(&scan, location).skip_while(|token| token.code != tok::IDENTITY_P);
    let identity = tokens
        .next()
        .ok_or_else(|| ParseError::internal_error("no IDENTITY at the location"))?;
    let mut end = identity.end as usize;
    let mut rest = tokens.peekable();
    if rest.peek().is_some_and(|token| token.code == LPAREN) {
        let mut depth = 0;
        for token in rest {
            if token.code == LPAREN {
                depth += 1;
            } else if token.code == RPAREN {
                depth -= 1;
            }
            end = token.end as usize;
            if depth == 0 {
                break;
            }
        }
    }
    Ok(end)
}

/// The byte offset just past the name that starts at byte offset
/// `location` of `sql`, with the schema that may be in front of it.
pub fn qualified_name_end(sql: &str, location: usize) -> Result<usize, ParseError> {
    let scan = scan(sql)?;
    let mut tokens = tokens_from(&scan, location);
    let first = tokens
        .next()
        .ok_or_else(|| ParseError::internal_error("no name at the location"))?;
    let mut end = first.end as usize;
    let mut rest = tokens.peekable();
    if rest.peek().is_some_and(|token| token.code == DOT) {
        rest.next();
        if let Some(ident) = rest.next() {
            end = ident.end as usize;
        }
    }
    Ok(end)
}

/// Whether `ident`, a bare lower-case identifier, is a keyword outside the
/// unreserved category: PostgreSQL's quote_identifier() looks the word up
/// in the same keyword list as its scanner.
pub(crate) fn keyword_requires_quoting(ident: &str) -> bool {
    pg_lexer::keywords::lookup(ident.as_bytes()).is_some_and(|keyword| {
        pg_lexer::keywords::keyword(keyword).category != KeywordCategory::Unreserved
    })
}

#[cfg(test)]
mod tests {
    use super::{parse, split_statements, ParseError, MAX_TREE_DEPTH};

    const TOO_DEEP: &str = "statement nests more deeply than the parser of tursopg accepts";

    /// `1+(1+(...))` with `levels` levels, whose tree is deeper for each
    /// level.
    fn nested_arithmetic(levels: usize) -> String {
        format!("SELECT {}1{}", "1+(".repeat(levels), ")".repeat(levels))
    }

    #[test]
    fn a_tree_as_deep_as_the_limit_is_parsed_and_a_deeper_one_is_refused() {
        let levels = (1..)
            .find(|&levels| {
                let parsed = pg_parser::parse(
                    &nested_arithmetic(levels + 1),
                    &pg_parser::ParseOptions::default(),
                )
                .unwrap();
                parsed.max_depth() > MAX_TREE_DEPTH
            })
            .unwrap();
        let parsed = parse(&nested_arithmetic(levels)).unwrap();
        assert!(parsed.output().max_depth() <= MAX_TREE_DEPTH);
        let error = parse(&nested_arithmetic(levels + 1)).unwrap_err();
        assert!(
            matches!(
                &error,
                ParseError::Sqlstate { sqlstate: "0A000", message, .. } if message == TOO_DEEP
            ),
            "{error:?}"
        );
    }

    /// split_statements does not walk the trees, so it takes trees of any
    /// depth, as pg_query's splitter does.
    #[test]
    fn split_statements_takes_trees_deeper_than_the_limit() {
        let deep = nested_arithmetic(MAX_TREE_DEPTH);
        let statements = split_statements(&format!("{deep}; SELECT 2")).unwrap();
        assert_eq!(statements, [deep, "SELECT 2".to_string()]);
    }

    /// A statement nested far more deeply than the limit is refused with an
    /// error, and not with a stack overflow, on the 2 MiB stack that tursopg
    /// runs a statement on.
    #[test]
    fn a_statement_nested_far_too_deeply_is_refused_on_a_2_mib_stack() {
        let sql = format!("SELECT 1{}", " + 1".repeat(100_000));
        let error = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || parse(&sql).map(|_| ()).unwrap_err().to_string())
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(error, TOO_DEEP);
    }
}
