//! The text of a row-level security condition as `CREATE POLICY` wrote it.
//! The catalog stores this text as the condition of the policy, and a load
//! of the schema reads it back.

use std::collections::HashMap;

use pg_ast::view::{NodeRef, View};
use pg_ast::{
    AExpr, AExprKind, Ast, Id, ListId, Loc, NodeId, PgString, SelectStmt, SetOperation, SubLink,
    SubLinkType,
};

use crate::translator::PostgreSQLTranslator;
use crate::ParseError;

/// The text of `condition`, the `USING` or `WITH CHECK` condition of a
/// policy, with its columns named without their table, as `pg_get_expr`
/// prints them. A condition can only read the columns of the policy's
/// table, and without the table's name the text stays valid after the
/// table is renamed. A condition that does not read back as the same expression is refused.
pub(crate) fn written_condition(condition: NodeRef<'_>) -> Result<String, ParseError> {
    let mut columns = Vec::new();
    for_each_node(condition, &mut |node| {
        if let NodeRef::ColumnRef(column) = node {
            let fields = column.fields();
            let names_a_column = matches!(fields.last(), Some(Some(NodeRef::String(_))));
            if names_a_column && fields.len() > 1 {
                columns.push(column);
            }
        }
    })?;
    // The columns lose their table in a copy of the arena, where the ids of
    // the nodes stay the same.
    let mut tree = condition.ast().clone();
    for column in columns {
        let fields = column.fields();
        let nskip = i32::try_from(fields.len() - 1)
            .map_err(|_| ParseError::internal_error("a column name of too many parts"))?;
        let field = tree
            .lists_mut()
            .list_copy_tail(fields.id(), nskip)
            .map_err(|_| ParseError::internal_error("a column name of too many parts"))?;
        tree.get_mut(column.id()).fields = field;
    }
    let condition = tree
        .view(condition.id())
        .ok_or_else(|| ParseError::internal_error("a policy condition outside its tree"))?;
    let text = deparse_expr(condition)?;
    let translator = PostgreSQLTranslator::new();
    let written = translator.translate_expr(condition)?;
    let read_back = translator.translate_function_body(&format!("SELECT {text}"));
    if read_back.ok() != Some(written) {
        return Err(ParseError::not_supported(
            "this expression in a policy condition",
        ));
    }
    Ok(text)
}

/// Calls `visit` with `node` and every node in it. These are the nodes the
/// translator accepts in an expression. A subquery's FROM is not visited,
/// because the engine refuses a policy whose subquery reads a table.
pub(crate) fn for_each_node<'a>(
    node: NodeRef<'a>,
    visit: &mut impl FnMut(NodeRef<'a>),
) -> Result<(), ParseError> {
    visit(node);
    let mut children = Vec::new();
    match node {
        NodeRef::AConst(_)
        | NodeRef::ColumnRef(_)
        | NodeRef::ParamRef(_)
        | NodeRef::SqlvalueFunction(_)
        | NodeRef::String(_)
        | NodeRef::AStar(_)
        | NodeRef::SetToDefault(_) => {}
        NodeRef::AExpr(expr) => children.extend(expr.lexpr().into_iter().chain(expr.rexpr())),
        NodeRef::BoolExpr(expr) => children.extend(expr.args().iter().flatten()),
        NodeRef::NullTest(test) => children.extend(test.arg()),
        NodeRef::BooleanTest(test) => children.extend(test.arg()),
        NodeRef::CaseExpr(case) => children.extend(
            case.arg()
                .into_iter()
                .chain(case.args().iter().flatten())
                .chain(case.defresult()),
        ),
        NodeRef::CaseWhen(when) => children.extend(when.expr().into_iter().chain(when.result())),
        NodeRef::CoalesceExpr(expr) => children.extend(expr.args().iter().flatten()),
        NodeRef::MinMaxExpr(expr) => children.extend(expr.args().iter().flatten()),
        NodeRef::CollateClause(collate) => children.extend(collate.arg()),
        NodeRef::TypeCast(cast) => children.extend(cast.arg()),
        NodeRef::FuncCall(call) => children.extend(
            call.args()
                .iter()
                .flatten()
                .chain(call.agg_order().iter().flatten())
                .chain(call.agg_filter()),
        ),
        NodeRef::SortBy(sort) => children.extend(sort.node()),
        NodeRef::SubLink(link) => {
            children.extend(link.testexpr().into_iter().chain(link.subselect()))
        }
        NodeRef::SelectStmt(select) => return for_each_node_of_select(select, visit),
        NodeRef::ResTarget(target) => {
            children.extend(target.indirection().iter().flatten().chain(target.val()))
        }
        NodeRef::RowExpr(row) => children.extend(row.args().iter().flatten()),
        NodeRef::AArrayExpr(array) => children.extend(array.elements().iter().flatten()),
        NodeRef::AIndirection(indirection) => children.extend(
            indirection
                .arg()
                .into_iter()
                .chain(indirection.indirection().iter().flatten()),
        ),
        NodeRef::AIndices(indices) => {
            children.extend(indices.lidx().into_iter().chain(indices.uidx()))
        }
        NodeRef::NamedArgExpr(arg) => children.extend(arg.arg()),
        NodeRef::List(list) => children.extend(list.items().iter().flatten()),
        _ => {
            return Err(ParseError::not_supported(
                "this expression in a stored definition",
            ))
        }
    }
    for child in children {
        for_each_node(child, visit)?;
    }
    Ok(())
}

fn for_each_node_of_select<'a>(
    select: View<'a, SelectStmt>,
    visit: &mut impl FnMut(NodeRef<'a>),
) -> Result<(), ParseError> {
    let children = select
        .distinct_clause()
        .iter()
        .chain(select.target_list().iter())
        .chain([select.where_clause()])
        .chain(select.group_clause().iter())
        .chain([select.having_clause()])
        .chain(select.values_lists().iter())
        .chain(select.sort_clause().iter())
        .chain([select.limit_offset(), select.limit_count()])
        .flatten();
    for child in children {
        for_each_node(child, visit)?;
    }
    for side in [select.larg(), select.rarg()].into_iter().flatten() {
        for_each_node_of_select(side, visit)?;
    }
    Ok(())
}

/// The text pg-deparse prints for `expr`: the text of the expression as a
/// WHERE clause holds it, with no parentheses around it.
pub(crate) fn deparse_expr(expr: NodeRef<'_>) -> Result<String, ParseError> {
    pg_deparse::deparse_expr(expr.ast(), expr.id())
        // pg-deparse refuses a tree that no parse builds, and a name too long
        // for PostgreSQL to read back.
        .map_err(|error| {
            ParseError::sqlstate(
                crate::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
                error.to_string(),
            )
        })
}

/// Rewrites `x IN (SELECT v)` with no FROM or other clause to `x = (SELECT v)`, which the
/// core computes once per statement. The two are equal, also for NULL. Stored text keeps IN.
/// The rewrite is made in `tree`, a copy of the arena that the caller makes. The result is
/// the id of the condition to translate: a new node when the rewrite replaces `condition`.
pub(crate) fn applied_condition(tree: &mut Ast, condition: NodeId) -> Result<NodeId, ParseError> {
    let root = tree
        .view(condition)
        .ok_or_else(|| ParseError::internal_error("a policy condition outside its tree"))?;
    let mut links = Vec::new();
    for_each_node(root, &mut |node| {
        let NodeRef::SubLink(link) = node else {
            return;
        };
        let is_in = link.sub_link_type() == SubLinkType::AnySublink && link.oper_name().is_empty();
        let has_one_value = matches!(
            link.subselect(),
            Some(NodeRef::SelectStmt(select)) if is_one_value(select)
        );
        if is_in && has_one_value {
            links.push(link.id());
        }
    })?;
    if links.is_empty() {
        return Ok(condition);
    }
    // The arena keeps the type of each node, so a SubLink cannot become an
    // A_Expr. Each rewritten SubLink gets a new A_Expr, and the nodes that
    // point at the SubLink point at the A_Expr. Every such node is in the
    // condition, but not every one is visited: for_each_node does not visit
    // the two sides of a UNION.
    let parents: Vec<NodeId> = root.descendants().map(|node| node.id()).collect();
    let equals = tree
        .strs_mut()
        .push("=")
        .map_err(|_| ParseError::internal_error("no room for the name of an operator"))?;
    let mut rewritten: HashMap<NodeId, Id<AExpr>> = HashMap::new();
    for link in links {
        if rewritten.contains_key(&link.node()) {
            continue;
        }
        let link_node = *tree.get(link);
        let scalar = tree.alloc(SubLink {
            sub_link_type: SubLinkType::ExprSublink,
            sub_link_id: 0,
            testexpr: None,
            oper_name: ListId::NIL,
            subselect: link_node.subselect,
            location: link_node.location,
        });
        let name = tree.alloc(PgString { sval: equals });
        let name = tree.lists_mut().list_make(&[Some(name.node())]);
        let expr = tree.alloc(AExpr {
            kind: AExprKind::AexprOp,
            name,
            lexpr: link_node.testexpr,
            rexpr: Some(scalar.node()),
            rexpr_list_start: Loc::UNKNOWN,
            rexpr_list_end: Loc::UNKNOWN,
            location: link_node.location,
        });
        rewritten.insert(link.node(), expr);
    }
    // The left side of a new A_Expr can be a SubLink that is rewritten too.
    let exprs: Vec<Id<AExpr>> = rewritten.values().copied().collect();
    for expr in exprs {
        let lexpr = &mut tree.get_mut(expr).lexpr;
        repoint(lexpr, &rewritten);
    }
    for parent in parents {
        repoint_children(tree, parent, &rewritten);
    }
    Ok(rewritten
        .get(&condition)
        .map_or(condition, |expr| expr.node()))
}

/// Points `child` at the new node of the SubLink that it points at, if
/// `rewritten` has one.
fn repoint(child: &mut Option<NodeId>, rewritten: &HashMap<NodeId, Id<AExpr>>) {
    if let Some(expr) = child.and_then(|id| rewritten.get(&id)) {
        *child = Some(expr.node());
    }
}

/// Points each child of `parent` that is a rewritten SubLink at its new
/// node. The parents of a SubLink that for_each_node visits are of the
/// types that it visits.
fn repoint_children(tree: &mut Ast, parent: NodeId, rewritten: &HashMap<NodeId, Id<AExpr>>) {
    let Some(node) = tree.view(parent) else {
        return;
    };
    let mut lists: Vec<ListId> = Vec::new();
    match node {
        NodeRef::AExpr(expr) => {
            let expr = tree.get_mut(expr.id());
            repoint(&mut expr.lexpr, rewritten);
            repoint(&mut expr.rexpr, rewritten);
        }
        NodeRef::BoolExpr(expr) => lists.push(expr.args().id()),
        NodeRef::NullTest(test) => repoint(&mut tree.get_mut(test.id()).arg, rewritten),
        NodeRef::BooleanTest(test) => repoint(&mut tree.get_mut(test.id()).arg, rewritten),
        NodeRef::CaseExpr(case) => {
            lists.push(case.args().id());
            let case = tree.get_mut(case.id());
            repoint(&mut case.arg, rewritten);
            repoint(&mut case.defresult, rewritten);
        }
        NodeRef::CaseWhen(when) => {
            let when = tree.get_mut(when.id());
            repoint(&mut when.expr, rewritten);
            repoint(&mut when.result, rewritten);
        }
        NodeRef::CoalesceExpr(expr) => lists.push(expr.args().id()),
        NodeRef::MinMaxExpr(expr) => lists.push(expr.args().id()),
        NodeRef::CollateClause(collate) => repoint(&mut tree.get_mut(collate.id()).arg, rewritten),
        NodeRef::TypeCast(cast) => repoint(&mut tree.get_mut(cast.id()).arg, rewritten),
        NodeRef::FuncCall(call) => {
            lists.extend([call.args().id(), call.agg_order().id()]);
            repoint(&mut tree.get_mut(call.id()).agg_filter, rewritten);
        }
        NodeRef::SortBy(sort) => repoint(&mut tree.get_mut(sort.id()).node, rewritten),
        NodeRef::SubLink(link) => {
            let link = tree.get_mut(link.id());
            repoint(&mut link.testexpr, rewritten);
            repoint(&mut link.subselect, rewritten);
        }
        NodeRef::SelectStmt(select) => {
            lists.extend([
                select.distinct_clause().id(),
                select.target_list().id(),
                select.group_clause().id(),
                select.values_lists().id(),
                select.sort_clause().id(),
            ]);
            let select = tree.get_mut(select.id());
            repoint(&mut select.where_clause, rewritten);
            repoint(&mut select.having_clause, rewritten);
            repoint(&mut select.limit_offset, rewritten);
            repoint(&mut select.limit_count, rewritten);
        }
        NodeRef::ResTarget(target) => {
            lists.push(target.indirection().id());
            repoint(&mut tree.get_mut(target.id()).val, rewritten);
        }
        NodeRef::RowExpr(row) => lists.push(row.args().id()),
        NodeRef::AArrayExpr(array) => lists.push(array.elements().id()),
        NodeRef::AIndirection(indirection) => {
            lists.push(indirection.indirection().id());
            repoint(&mut tree.get_mut(indirection.id()).arg, rewritten);
        }
        NodeRef::AIndices(indices) => {
            let indices = tree.get_mut(indices.id());
            repoint(&mut indices.lidx, rewritten);
            repoint(&mut indices.uidx, rewritten);
        }
        NodeRef::NamedArgExpr(arg) => repoint(&mut tree.get_mut(arg.id()).arg, rewritten),
        NodeRef::List(list) => lists.push(list.items().id()),
        _ => {}
    }
    for list in lists {
        for cell in tree.lists_mut().items_mut(list) {
            repoint(cell, rewritten);
        }
    }
}

/// Whether `select` is `SELECT v` with one value and no other clause.
pub(crate) fn is_one_value(select: View<'_, SelectStmt>) -> bool {
    select.target_list().len() == 1
        && select.from_clause().is_empty()
        && select.where_clause().is_none()
        && select.group_clause().is_empty()
        && select.having_clause().is_none()
        && select.window_clause().is_empty()
        && select.distinct_clause().is_empty()
        && select.values_lists().is_empty()
        && select.sort_clause().is_empty()
        && select.limit_count().is_none()
        && select.limit_offset().is_none()
        && select.locking_clause().is_empty()
        && select.with_clause().is_none()
        && select.into_clause().is_none()
        && select.op() == SetOperation::SetopNone
}

#[cfg(test)]
mod tests {
    use super::applied_condition;
    use pg_ast::view::{NodeRef, View};
    use pg_ast::walk::equal;
    use pg_ast::CreatePolicyStmt;

    /// The policy of `CREATE POLICY p ON t USING (condition)`.
    fn policy(parsed: &crate::ParseResult) -> View<'_, CreatePolicyStmt> {
        match crate::first_statement(parsed) {
            Some(NodeRef::CreatePolicyStmt(policy)) => policy,
            other => panic!("not a policy: {other:?}"),
        }
    }

    /// Asserts that applied_condition rewrites the condition `written` to
    /// the tree of the condition `applied`.
    fn assert_applied(written: &str, applied: &str) {
        let parse = |condition: &str| {
            crate::parse(&format!("CREATE POLICY p ON t USING ({condition})")).unwrap()
        };
        let (written_parse, applied_parse) = (parse(written), parse(applied));
        let written_policy = policy(&written_parse);
        let mut tree = written_policy.ast().clone();
        let root = applied_condition(&mut tree, written_policy.qual().unwrap().id()).unwrap();
        let expected = policy(&applied_parse);
        assert!(
            equal(&tree, root, expected.ast(), expected.qual().unwrap().id()),
            "{written} does not become {applied}: {}",
            pg_deparse::deparse_expr(&tree, root).unwrap()
        );
    }

    #[test]
    fn in_of_one_value_becomes_equals() {
        assert_applied("x IN (SELECT 1)", "x = (SELECT 1)");
        assert_applied("a AND x IN (SELECT 1)", "a AND x = (SELECT 1)");
        assert_applied("f(x IN (SELECT 1))", "f(x = (SELECT 1))");
        assert_applied(
            "CASE WHEN x IN (SELECT 1) THEN 1 END = 1",
            "CASE WHEN x = (SELECT 1) THEN 1 END = 1",
        );
        assert_applied("x NOT IN (SELECT 1)", "NOT (x = (SELECT 1))");
    }

    #[test]
    fn a_rewritten_in_can_hold_another() {
        assert_applied(
            "(x IN (SELECT 1)) IN (SELECT true)",
            "(x = (SELECT 1)) = (SELECT true)",
        );
        assert_applied(
            "x IN (SELECT y IN (SELECT 1))",
            "x = (SELECT y = (SELECT 1))",
        );
    }

    #[test]
    fn an_in_in_a_side_of_a_union_is_rewritten() {
        // for_each_node visits the clauses of the sides of a UNION, but not
        // the sides themselves, which are the parents of the clauses.
        assert_applied(
            "x IN (SELECT 1 WHERE y IN (SELECT 2) UNION SELECT 3)",
            "x IN (SELECT 1 WHERE y = (SELECT 2) UNION SELECT 3)",
        );
    }

    #[test]
    fn other_subqueries_are_kept() {
        for condition in [
            "x IN (SELECT 1 FROM t)",
            "x IN (SELECT 1, 2)",
            "x IN (SELECT 1 WHERE true)",
            "x IN (SELECT 1 LIMIT 1)",
            "x = ANY (SELECT 1)",
            "x IN (1, 2)",
            "EXISTS (SELECT 1)",
            "x = (SELECT 1)",
        ] {
            assert_applied(condition, condition);
        }
    }
}
