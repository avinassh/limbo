//! The text of a row-level security condition as `CREATE POLICY` wrote it.
//! The catalogs show it when they cannot print the condition as
//! PostgreSQL's `pg_get_expr` does.
//!
//! pg_query deparses the condition's tree; this parser has no deparser, and
//! takes the text from the source instead (PG_PARSER_PORT.md): the text
//! between the brackets of the policy's `USING` or `WITH CHECK` clause.

use pg_ast::view::{NodeRef, View};
use pg_ast::{RangeVar, SelectStmt};
use pg_grammar_tables::active::tok;
use pg_lexer::keywords::KeywordCategory;

use crate::ParseError;

/// The text of `condition`, the `USING` (`using`) or `WITH CHECK` condition
/// of the policy on `table`, with its columns named without their table, as
/// `pg_get_expr` prints them. A condition can only read the columns of the
/// policy's table, and without the table's name the text stays valid after
/// the table is renamed. A condition whose text does not parse back is
/// refused.
pub(crate) fn written_condition(
    table: View<'_, RangeVar>,
    using: bool,
    condition: NodeRef<'_>,
) -> Result<String, ParseError> {
    let columns = qualified_columns(condition)?;
    let source = condition.ast().source();
    let scan = crate::scan(source)?;
    // The clauses follow the table's name: `ON table [AS ...] [FOR ...]
    // [TO ...] [USING (...)] [WITH CHECK (...)]`.
    let from = usize::try_from(table.location()).unwrap_or(0);
    let tokens: Vec<_> = scan
        .tokens()
        .iter()
        .skip_while(|token| (token.start as usize) < from)
        .copied()
        .collect();
    let no_text = || ParseError::internal_error("no text for the policy condition");
    let keyword = if using {
        crate::outside_brackets(&tokens, |token| token.code == tok::USING)
    } else {
        let at = crate::outside_brackets(&tokens, |token| token.code == tok::WITH);
        at.filter(|&at| {
            tokens
                .get(at + 1)
                .is_some_and(|token| token.code == tok::CHECK)
        })
        .map(|at| at + 1)
    };
    let open = keyword.map(|at| at + 1).ok_or_else(no_text)?;
    let close = crate::closing(&tokens, open).ok_or_else(no_text)?;
    let (first, last) = (open + 1, close.checked_sub(1).ok_or_else(no_text)?);
    let (Some(first_token), Some(last_token)) = (tokens.get(first), tokens.get(last)) else {
        return Err(no_text());
    };
    let start = first_token.start as usize;
    let mut text = source
        .get(start..last_token.end as usize)
        .ok_or_else(no_text)?
        .to_string();
    // `t.c` becomes `c`: the cut runs from the column's first token to its
    // last name, which keeps the quotes it is written with, or gets them
    // when it is a keyword that cannot stand alone.
    let mut cuts = Vec::new();
    for (location, parts, name) in columns {
        let Some(at) = (first..=last).find(|&i| tokens[i].start as i32 == location) else {
            continue;
        };
        let Some(kept) = tokens.get(at + 2 * (parts - 1)) else {
            continue;
        };
        let reserved = kept
            .keyword_category()
            .is_some_and(|category| category != KeywordCategory::Unreserved);
        let written = if reserved {
            format!("\"{}\"", name.replace('"', "\"\""))
        } else {
            source[kept.start as usize..kept.end as usize].to_string()
        };
        cuts.push((tokens[at].start as usize, kept.end as usize, written));
    }
    cuts.sort_by_key(|cut| std::cmp::Reverse(cut.0));
    for (from, to, name) in cuts {
        text.replace_range(from - start..to - start, &name);
    }
    if crate::parse(&format!("SELECT {text}")).is_err() {
        return Err(ParseError::not_supported(
            "this expression in a policy condition",
        ));
    }
    Ok(text)
}

/// The columns that `condition` names with a table: the location, the
/// number of names and the last name of each. Only the nodes the translator
/// accepts in an expression are walked, and any other is refused. A
/// subquery's FROM is not walked, because the engine refuses a policy whose
/// subquery reads a table.
fn qualified_columns(condition: NodeRef<'_>) -> Result<Vec<(i32, usize, String)>, ParseError> {
    let mut columns = Vec::new();
    let mut pending = vec![condition];
    while let Some(node) = pending.pop() {
        let mut children = Vec::new();
        match node {
            NodeRef::ColumnRef(column) => {
                let fields = column.fields();
                if let Some(Some(NodeRef::String(name))) = fields.last() {
                    if fields.len() > 1 {
                        columns.push((column.location(), fields.len(), name.sval().to_string()));
                    }
                }
            }
            NodeRef::AConst(_)
            | NodeRef::ParamRef(_)
            | NodeRef::SqlvalueFunction(_)
            | NodeRef::String(_)
            | NodeRef::AStar(_)
            | NodeRef::SetToDefault(_) => {}
            NodeRef::AExpr(expr) => children.extend([expr.lexpr(), expr.rexpr()]),
            NodeRef::BoolExpr(expr) => children.extend(expr.args()),
            NodeRef::NullTest(test) => children.push(test.arg()),
            NodeRef::BooleanTest(test) => children.push(test.arg()),
            NodeRef::CaseExpr(case) => {
                children.push(case.arg());
                children.extend(case.args());
                children.push(case.defresult());
            }
            NodeRef::CaseWhen(when) => children.extend([when.expr(), when.result()]),
            NodeRef::CoalesceExpr(expr) => children.extend(expr.args()),
            NodeRef::MinMaxExpr(expr) => children.extend(expr.args()),
            NodeRef::CollateClause(collate) => children.push(collate.arg()),
            NodeRef::TypeCast(cast) => children.push(cast.arg()),
            NodeRef::FuncCall(call) => {
                children.extend(call.args());
                children.extend(call.agg_order());
                children.push(call.agg_filter());
            }
            NodeRef::SortBy(sort) => children.push(sort.node()),
            NodeRef::SubLink(link) => children.extend([link.testexpr(), link.subselect()]),
            NodeRef::SelectStmt(select) => select_children(select, &mut children),
            NodeRef::ResTarget(target) => {
                children.extend(target.indirection());
                children.push(target.val());
            }
            NodeRef::RowExpr(row) => children.extend(row.args()),
            NodeRef::AArrayExpr(array) => children.extend(array.elements()),
            NodeRef::AIndirection(indirection) => {
                children.push(indirection.arg());
                children.extend(indirection.indirection());
            }
            NodeRef::AIndices(indices) => children.extend([indices.lidx(), indices.uidx()]),
            NodeRef::NamedArgExpr(arg) => children.push(arg.arg()),
            NodeRef::List(items) => children.extend(items.items()),
            _ => {
                return Err(ParseError::not_supported(
                    "this expression in a policy condition",
                ))
            }
        }
        pending.extend(children.into_iter().flatten().rev());
    }
    Ok(columns)
}

/// The parts of a SELECT that `qualified_columns` walks: all but FROM, and
/// both sides of a set operation.
fn select_children<'a>(select: View<'a, SelectStmt>, children: &mut Vec<Option<NodeRef<'a>>>) {
    children.extend(select.distinct_clause());
    children.extend(select.target_list());
    children.push(select.where_clause());
    children.extend(select.group_clause());
    children.push(select.having_clause());
    children.extend(select.values_lists());
    children.extend(select.sort_clause());
    children.push(select.limit_offset());
    children.push(select.limit_count());
    children.push(select.larg().map(NodeRef::SelectStmt));
    children.push(select.rarg().map(NodeRef::SelectStmt));
}
