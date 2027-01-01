//! The text of a row-level security condition as `CREATE POLICY` wrote it.
//! The catalog stores this text as the condition of the policy, and a load
//! of the schema reads it back.

use crate::pg_query;
use pg_query::protobuf::{Node, SelectStmt};
use pg_query::NodeEnum;

use crate::translator::PostgreSQLTranslator;
use crate::ParseError;

/// The text of `condition`, the `USING` or `WITH CHECK` condition of a
/// policy, with its columns named without their table, as `pg_get_expr`
/// prints them. A condition can only read the columns of the policy's
/// table, and without the table's name the text stays valid after the
/// table is renamed. A condition that does not read back as the same expression is refused.
pub(crate) fn written_condition(mut condition: Node) -> Result<String, ParseError> {
    for_each_node(&mut condition, &mut |node| {
        if let NodeEnum::ColumnRef(column) = node {
            let names_a_column = matches!(
                column.fields.last().and_then(|field| field.node.as_ref()),
                Some(NodeEnum::String(_))
            );
            if names_a_column && column.fields.len() > 1 {
                column.fields.drain(..column.fields.len() - 1);
            }
        }
    })?;
    let translator = PostgreSQLTranslator::new();
    let written = translator.translate_expr(&condition)?;
    let text = deparse_expr(&mut condition)?;
    match translator.translate_function_body(&format!("SELECT {text}")) {
        Ok(read_back) if read_back == written => Ok(text),
        // The read-back runs deeper in the stack than the translation of the
        // statement, so it can fail with a depth error alone.
        Err(
            error @ ParseError::Sqlstate {
                sqlstate: crate::errcodes::ERRCODE_STATEMENT_TOO_COMPLEX,
                ..
            },
        ) => Err(error),
        _ => Err(ParseError::not_supported(
            "this expression in a policy condition",
        )),
    }
}

/// Calls `visit` with `node` and every node in it, each node before the nodes in it. These
/// are the nodes the translator accepts in an expression. A subquery's FROM is not visited,
/// because the engine refuses a policy whose subquery reads a table.
pub(crate) fn for_each_node(
    node: &mut Node,
    visit: &mut impl FnMut(&mut NodeEnum),
) -> Result<(), ParseError> {
    walk_nodes!(node, visit, mut)
}

/// [for_each_node] for a tree that the walk does not change.
pub(crate) fn for_each_node_ref(
    node: &Node,
    visit: &mut impl FnMut(&NodeEnum),
) -> Result<(), ParseError> {
    walk_nodes!(node, visit)
}

/// The body of [for_each_node] and [for_each_node_ref]. With `mut`, it walks mutable
/// references. The walk keeps the nodes still to visit in a vector, not on the stack of the
/// thread, so a deep tree cannot overflow that stack.
macro_rules! walk_nodes {
    ($node:expr, $visit:expr $(, $mut:tt)?) => {{
        enum Part<'a> {
            Node(&'a $($mut)? Node),
            Select(&'a $($mut)? SelectStmt),
        }
        let mut pending = vec![Part::Node($node)];
        let mut children = Vec::new();
        while let Some(part) = pending.pop() {
            let node = match part {
                Part::Node(node) => node,
                Part::Select(select) => {
                    children.extend(
                        (& $($mut)? select.distinct_clause)
                            .into_iter()
                            .chain(& $($mut)? select.target_list)
                            .chain(boxed(& $($mut)? select.where_clause))
                            .chain(& $($mut)? select.group_clause)
                            .chain(boxed(& $($mut)? select.having_clause))
                            .chain(& $($mut)? select.values_lists)
                            .chain(& $($mut)? select.sort_clause)
                            .chain(boxed(& $($mut)? select.limit_offset))
                            .chain(boxed(& $($mut)? select.limit_count))
                            .map(Part::Node),
                    );
                    children.extend(
                        boxed(& $($mut)? select.larg)
                            .chain(boxed(& $($mut)? select.rarg))
                            .map(Part::Select),
                    );
                    pending.extend(children.drain(..).rev());
                    continue;
                }
            };
            let Some(node) = & $($mut)? node.node else {
                continue;
            };
            $visit(& $($mut)? *node);
            match node {
                NodeEnum::AConst(_)
                | NodeEnum::ColumnRef(_)
                | NodeEnum::ParamRef(_)
                | NodeEnum::SqlvalueFunction(_)
                | NodeEnum::String(_)
                | NodeEnum::AStar(_)
                | NodeEnum::SetToDefault(_) => {}
                NodeEnum::AExpr(expr) => children.extend(
                    boxed(& $($mut)? expr.lexpr)
                        .chain(boxed(& $($mut)? expr.rexpr))
                        .map(Part::Node),
                ),
                NodeEnum::BoolExpr(expr) => {
                    children.extend((& $($mut)? expr.args).into_iter().map(Part::Node))
                }
                NodeEnum::NullTest(test) => {
                    children.extend(boxed(& $($mut)? test.arg).map(Part::Node))
                }
                NodeEnum::BooleanTest(test) => {
                    children.extend(boxed(& $($mut)? test.arg).map(Part::Node))
                }
                NodeEnum::CaseExpr(case) => children.extend(
                    boxed(& $($mut)? case.arg)
                        .chain(& $($mut)? case.args)
                        .chain(boxed(& $($mut)? case.defresult))
                        .map(Part::Node),
                ),
                NodeEnum::CaseWhen(when) => children.extend(
                    boxed(& $($mut)? when.expr)
                        .chain(boxed(& $($mut)? when.result))
                        .map(Part::Node),
                ),
                NodeEnum::CoalesceExpr(expr) => {
                    children.extend((& $($mut)? expr.args).into_iter().map(Part::Node))
                }
                NodeEnum::MinMaxExpr(expr) => {
                    children.extend((& $($mut)? expr.args).into_iter().map(Part::Node))
                }
                NodeEnum::CollateClause(collate) => {
                    children.extend(boxed(& $($mut)? collate.arg).map(Part::Node))
                }
                NodeEnum::TypeCast(cast) => {
                    children.extend(boxed(& $($mut)? cast.arg).map(Part::Node))
                }
                NodeEnum::FuncCall(call) => children.extend(
                    (& $($mut)? call.args)
                        .into_iter()
                        .chain(& $($mut)? call.agg_order)
                        .chain(boxed(& $($mut)? call.agg_filter))
                        .map(Part::Node),
                ),
                NodeEnum::SortBy(sort) => {
                    children.extend(boxed(& $($mut)? sort.node).map(Part::Node))
                }
                NodeEnum::SubLink(link) => children.extend(
                    boxed(& $($mut)? link.testexpr)
                        .chain(boxed(& $($mut)? link.subselect))
                        .map(Part::Node),
                ),
                NodeEnum::SelectStmt(select) => children.push(Part::Select(select)),
                NodeEnum::ResTarget(target) => children.extend(
                    (& $($mut)? target.indirection)
                        .into_iter()
                        .chain(boxed(& $($mut)? target.val))
                        .map(Part::Node),
                ),
                NodeEnum::RowExpr(row) => {
                    children.extend((& $($mut)? row.args).into_iter().map(Part::Node))
                }
                NodeEnum::AArrayExpr(array) => {
                    children.extend((& $($mut)? array.elements).into_iter().map(Part::Node))
                }
                NodeEnum::AIndirection(indirection) => children.extend(
                    boxed(& $($mut)? indirection.arg)
                        .chain(& $($mut)? indirection.indirection)
                        .map(Part::Node),
                ),
                NodeEnum::AIndices(indices) => children.extend(
                    boxed(& $($mut)? indices.lidx)
                        .chain(boxed(& $($mut)? indices.uidx))
                        .map(Part::Node),
                ),
                NodeEnum::NamedArgExpr(arg) => {
                    children.extend(boxed(& $($mut)? arg.arg).map(Part::Node))
                }
                NodeEnum::List(list) => {
                    children.extend((& $($mut)? list.items).into_iter().map(Part::Node))
                }
                _ => {
                    return Err(ParseError::not_supported(
                        "this expression in a stored definition",
                    ))
                }
            }
            // The first child is visited first.
            pending.extend(children.drain(..).rev());
        }
        Ok(())
    }};
}
use walk_nodes;

/// The node in `node`, if there is one. With a mutable `node`, a mutable node.
fn boxed<B: Boxed>(node: B) -> std::option::IntoIter<B::Node> {
    node.boxed()
}

/// An optional boxed node that [boxed] reads through a shared or a mutable reference.
trait Boxed {
    type Node;

    fn boxed(self) -> std::option::IntoIter<Self::Node>;
}

impl<'a, T> Boxed for &'a Option<Box<T>> {
    type Node = &'a T;

    fn boxed(self) -> std::option::IntoIter<&'a T> {
        self.as_deref().into_iter()
    }
}

impl<'a, T> Boxed for &'a mut Option<Box<T>> {
    type Node = &'a mut T;

    fn boxed(self) -> std::option::IntoIter<&'a mut T> {
        self.as_deref_mut().into_iter()
    }
}

/// The text pg_query prints for `expr`. The deparser reads `expr` in place, and `expr` is
/// the same after the call: a copy of a deep tree could use all of the stack.
pub(crate) fn deparse_expr(expr: &mut Node) -> Result<String, ParseError> {
    use pg_query::protobuf::{LimitOption, ResTarget, SetOperation};

    let select = SelectStmt {
        target_list: vec![Node {
            node: Some(NodeEnum::ResTarget(Box::new(ResTarget {
                val: Some(Box::new(std::mem::take(expr))),
                ..Default::default()
            }))),
        }],
        op: SetOperation::SetopNone as i32,
        limit_option: LimitOption::Default as i32,
        ..Default::default()
    };
    let statement = parse_result_of(NodeEnum::SelectStmt(Box::new(select)));
    // pg_query fails to deparse only a node that it does not support.
    let sql = deparse(&statement, |error| {
        ParseError::sqlstate(
            crate::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
            error.to_string(),
        )
    });
    *expr = statement
        .stmts
        .into_iter()
        .next()
        .and_then(|statement| statement.stmt?.node)
        .and_then(|select| match select {
            NodeEnum::SelectStmt(select) => select.target_list.into_iter().next()?.node,
            _ => None,
        })
        .and_then(|target| match target {
            NodeEnum::ResTarget(target) => target.val,
            _ => None,
        })
        .map(|value| *value)
        .expect("the deparser does not change the statement");
    let sql = sql?;
    sql.strip_prefix("SELECT ")
        .map(str::to_string)
        .ok_or_else(|| {
            ParseError::internal_error(format!("unexpected deparse of an expression: {sql}"))
        })
}

/// The text pg_query prints for the statement `statement`. Unlike `NodeEnum::deparse`, it
/// takes the statement, so that no copy of a deep tree uses all of the stack. See [deparse]
/// for the errors.
pub(crate) fn deparse_statement(
    statement: NodeEnum,
    unsupported: impl FnOnce(pg_query::Error) -> ParseError,
) -> Result<String, ParseError> {
    deparse(&parse_result_of(statement), unsupported)
}

/// The text pg_query prints for `statements`. The deparser checks the stack as PostgreSQL
/// does, which gives the depth error. For another error, `unsupported` gives the error.
pub(crate) fn deparse(
    statements: &pg_query::protobuf::ParseResult,
    unsupported: impl FnOnce(pg_query::Error) -> ParseError,
) -> Result<String, ParseError> {
    statements
        .deparse(pg_query::DeparseOptions::default())
        .map_err(|error| deparse_error(error, unsupported))
}

fn deparse_error(
    error: pg_query::Error,
    unsupported: impl FnOnce(pg_query::Error) -> ParseError,
) -> ParseError {
    crate::depth::depth_error(&error).unwrap_or_else(|| unsupported(error))
}

/// A parse result with the one statement `statement`, the input of the deparser.
fn parse_result_of(statement: NodeEnum) -> pg_query::protobuf::ParseResult {
    pg_query::protobuf::ParseResult {
        // libpg_query does not read the version.
        version: 0,
        stmts: vec![pg_query::protobuf::RawStmt {
            stmt: Some(Box::new(Node {
                node: Some(statement),
            })),
            stmt_location: 0,
            stmt_len: 0,
        }],
    }
}

/// Rewrites `x IN (SELECT v)` with no FROM or other clause to `x = (SELECT v)`, which the
/// core computes once per statement. The two are equal, also for NULL. Stored text keeps IN.
pub(crate) fn applied_condition(condition: &mut Node) -> Result<(), ParseError> {
    use pg_query::protobuf::{AExpr, AExprKind, SubLink, SubLinkType};

    for_each_node(condition, &mut |node| {
        let NodeEnum::SubLink(link) = node else {
            return;
        };
        let is_in = link.sub_link_type() == SubLinkType::AnySublink && link.oper_name.is_empty();
        let has_one_value = matches!(
            link.subselect.as_deref().and_then(|select| select.node.as_ref()),
            Some(NodeEnum::SelectStmt(select)) if is_one_value(select)
        );
        if !is_in || !has_one_value {
            return;
        }
        let scalar = SubLink {
            sub_link_type: SubLinkType::ExprSublink as i32,
            subselect: link.subselect.take(),
            location: link.location,
            ..Default::default()
        };
        *node = NodeEnum::AExpr(Box::new(AExpr {
            kind: AExprKind::AexprOp as i32,
            name: vec![Node {
                node: Some(NodeEnum::String(pg_query::protobuf::String {
                    sval: "=".to_string(),
                })),
            }],
            lexpr: link.testexpr.take(),
            rexpr: Some(Box::new(Node {
                node: Some(NodeEnum::SubLink(Box::new(scalar))),
            })),
            location: link.location,
            ..Default::default()
        }));
    })
}

/// Whether `select` is `SELECT v` with one value and no other clause.
pub(crate) fn is_one_value(select: &SelectStmt) -> bool {
    use pg_query::protobuf::SetOperation;

    select.target_list.len() == 1
        && select.from_clause.is_empty()
        && select.where_clause.is_none()
        && select.group_clause.is_empty()
        && select.having_clause.is_none()
        && select.window_clause.is_empty()
        && select.distinct_clause.is_empty()
        && select.values_lists.is_empty()
        && select.sort_clause.is_empty()
        && select.limit_count.is_none()
        && select.limit_offset.is_none()
        && select.locking_clause.is_empty()
        && select.with_clause.is_none()
        && select.into_clause.is_none()
        && select.op() == SetOperation::SetopNone
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deparser checks the stack as PostgreSQL does. Its error is the depth error, and
    /// not the error of a node that the deparser does not support.
    #[test]
    fn a_deparse_error_of_the_stack_is_the_depth_error() {
        let unsupported = |error: pg_query::Error| ParseError::not_supported(error);
        let stack = pg_query::Error::Parse(turso_ast::stack::LIMIT_EXCEEDED.to_string());
        assert!(matches!(
            deparse_error(stack, unsupported),
            ParseError::Sqlstate {
                sqlstate: "54001",
                ..
            }
        ));
        let node = pg_query::Error::Parse("unsupported node type".to_string());
        assert!(matches!(
            deparse_error(node, unsupported),
            ParseError::Sqlstate {
                sqlstate: "0A000",
                ..
            }
        ));
    }
}
