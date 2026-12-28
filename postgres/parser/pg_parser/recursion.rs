//! Port of the `WITH RECURSIVE` checks of `parse_cte.c`: `makeDependencyGraph` and
//! `checkWellFormedRecursion`. The walkers read every field of the parse tree that holds
//! nodes. pg_query's version read the tree as JSON, whose fields come in the order of their
//! names, and the order decides the error of a query with two faults. So the walk keeps that
//! order, and a test checks it against pg_ast's list of the fields of each node type.

use std::collections::BTreeSet;

use pg_ast::view::{ListRef, NodeRef, View};
use pg_ast::walk::Child;
use pg_ast::{CommonTableExpr, JoinType, RangeVar, SelectStmt, SetOperation, WithClause};

use crate::errcodes::{ERRCODE_FEATURE_NOT_SUPPORTED, ERRCODE_INVALID_RECURSION};
use crate::ParseError;

/// Checks the queries of a `WITH RECURSIVE`, as PostgreSQL does before it analyzes them.
/// Returns for each query whether it reads itself.
pub(crate) fn check_recursive_with(
    ctes: &[View<'_, CommonTableExpr>],
) -> Result<Vec<bool>, ParseError> {
    let names: Vec<&str> = ctes
        .iter()
        .map(|cte| cte.ctename().unwrap_or_default())
        .collect();
    let queries: Vec<Option<NodeRef<'_>>> = ctes.iter().map(|cte| cte.ctequery()).collect();

    // Port of makeDependencyGraph.
    let mut depends_on = Vec::with_capacity(ctes.len());
    let mut recursive = Vec::with_capacity(ctes.len());
    for (current, query) in queries.iter().enumerate() {
        let mut walker = DependencyWalker {
            names: &names,
            current,
            inner_withs: Vec::new(),
            depends_on: BTreeSet::new(),
            recursive: false,
        };
        walk_children(*query, &mut |node| walker.node(node))?;
        depends_on.push(walker.depends_on);
        recursive.push(walker.recursive);
    }
    // PostgreSQL checks each query after the queries that it reads.
    let mut order: Vec<usize> = (0..ctes.len()).collect();
    for position in 0..order.len() {
        let Some(free) = (position..order.len()).find(|&item| depends_on[order[item]].is_empty())
        else {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "mutual recursion between WITH items is not implemented",
            ));
        };
        order.swap(position, free);
        for later in position + 1..order.len() {
            depends_on[order[later]].remove(&order[position]);
        }
    }

    for &item in &order {
        if recursive[item] {
            check_well_formed_recursion(names[item], queries[item])?;
        } else if inner_recursive_with_names(queries[item], names[item]) {
            // FIXME(pg-with-scope): PostgreSQL lets a query of WITH RECURSIVE see later queries.
            // Core sees only earlier ones. A scope that the dialect gives replaces this.
            return Err(ParseError::not_supported(format!(
                "a WITH RECURSIVE in query \"{0}\" that has a query with the name \"{0}\"",
                names[item]
            )));
        }
    }
    Ok(recursive)
}

/// Whether a WITH RECURSIVE in `query` gives the name `name` to a query.
fn inner_recursive_with_names(query: Option<NodeRef<'_>>, name: &str) -> bool {
    query
        .into_iter()
        .flat_map(NodeRef::descendants)
        .any(|node| {
            with_clause(node).is_some_and(|with| {
                with.recursive() && inner_ctes(with).iter().any(|(inner, _)| *inner == name)
            })
        })
}

/// The WITH clause of `node`. Only SELECT, INSERT, UPDATE, DELETE and MERGE have one.
fn with_clause(node: NodeRef<'_>) -> Option<View<'_, WithClause>> {
    match node {
        NodeRef::SelectStmt(statement) => statement.with_clause(),
        NodeRef::InsertStmt(statement) => statement.with_clause(),
        NodeRef::UpdateStmt(statement) => statement.with_clause(),
        NodeRef::DeleteStmt(statement) => statement.with_clause(),
        NodeRef::MergeStmt(statement) => statement.with_clause(),
        _ => None,
    }
}

/// Port of the `makeDependencyGraph` walker: finds the queries that one query reads.
struct DependencyWalker<'a> {
    names: &'a [&'a str],
    /// The index of the query that the walker reads.
    current: usize,
    /// The names that each enclosing WITH clause gives to its queries.
    inner_withs: Vec<Vec<&'a str>>,
    depends_on: BTreeSet<usize>,
    recursive: bool,
}

impl<'a> DependencyWalker<'a> {
    /// Port of `makeDependencyGraphWalker`.
    fn node(&mut self, node: NodeRef<'a>) -> Result<(), ParseError> {
        match node {
            NodeRef::RangeVar(table) => {
                let Some(name) = cte_reference(table, &self.inner_withs) else {
                    return Ok(());
                };
                match self.names.iter().position(|cte| *cte == name) {
                    Some(item) if item == self.current => self.recursive = true,
                    Some(item) => {
                        self.depends_on.insert(item);
                    }
                    None => {}
                }
                Ok(())
            }
            _ => match with_clause(node) {
                Some(with) => self.walk_inner_with(node, with),
                None => walk_node_children(node, &mut |node| self.node(node)),
            },
        }
    }

    /// Port of `WalkInnerWith`.
    fn walk_inner_with(
        &mut self,
        statement: NodeRef<'a>,
        with: View<'a, WithClause>,
    ) -> Result<(), ParseError> {
        let ctes = inner_ctes(with);
        let level = self.inner_withs.len();
        if with.recursive() {
            self.inner_withs
                .push(ctes.iter().map(|(name, _)| *name).collect());
            for &(_, query) in &ctes {
                walk_children(query, &mut |node| self.node(node))?;
            }
        } else {
            self.inner_withs.push(Vec::new());
            for &(name, query) in &ctes {
                walk_children(query, &mut |node| self.node(node))?;
                self.inner_withs[level].push(name);
            }
        }
        walk_node_children(statement, &mut |node| self.node(node))?;
        self.inner_withs.pop();
        Ok(())
    }
}

/// Where a `checkWellFormedRecursion` walker is in the query.
#[derive(Clone, Copy, PartialEq)]
enum RecursionContext {
    Ok,
    NonRecursiveTerm,
    Sublink,
    OuterJoin,
    Intersect,
    Except,
}

/// Port of `checkWellFormedRecursion` for a query `name` that reads itself.
fn check_well_formed_recursion(name: &str, query: Option<NodeRef<'_>>) -> Result<(), ParseError> {
    let invalid = |message: String| ParseError::sqlstate(ERRCODE_INVALID_RECURSION, message);
    let Some(NodeRef::SelectStmt(statement)) = query else {
        return Err(invalid(format!(
            "recursive query \"{name}\" must not contain data-modifying statements"
        )));
    };
    if statement.op() != SetOperation::SetopUnion {
        return Err(invalid(format!(
            "recursive query \"{name}\" does not have the form non-recursive-term UNION [ALL] recursive-term"
        )));
    }
    let walker = |context| WellFormedWalker {
        name,
        inner_withs: Vec::new(),
        context,
        self_references: 0,
    };
    // PostgreSQL checks the WITH clause before the UNION terms, so a reference in it gets
    // this error.
    if let Some(with) = statement.with_clause() {
        let mut walker = walker(RecursionContext::Sublink);
        walk_children(with.ctes(), &mut |node| walker.node(node))?;
    }
    // LIMIT ALL, LIMIT NULL and OFFSET NULL count too: the parse tree has a NULL constant.
    let clause = if !statement.sort_clause().is_empty() {
        Some("ORDER BY")
    } else if statement.limit_offset().is_some() {
        Some("OFFSET")
    } else if statement.limit_count().is_some() {
        Some("LIMIT")
    } else if !statement.locking_clause().is_empty() {
        Some("FOR UPDATE/SHARE")
    } else {
        None
    };
    if let Some(clause) = clause {
        return Err(ParseError::sqlstate(
            ERRCODE_FEATURE_NOT_SUPPORTED,
            format!("{clause} in a recursive query is not implemented"),
        ));
    }
    walker(RecursionContext::NonRecursiveTerm).select_arm(statement.larg())?;
    let mut recursive_term = walker(RecursionContext::Ok);
    recursive_term.select_arm(statement.rarg())?;
    if recursive_term.self_references != 1 {
        // PostgreSQL raises this error for a reference in the WITH clause of a data-modifying
        // statement.
        return Err(ParseError::internal_error("missing recursive reference"));
    }
    Ok(())
}

/// The `checkWellFormedRecursion` walker for one part of a query that reads itself.
struct WellFormedWalker<'a> {
    name: &'a str,
    /// The names that each enclosing WITH clause gives to its queries.
    inner_withs: Vec<Vec<&'a str>>,
    context: RecursionContext,
    self_references: usize,
}

impl<'a> WellFormedWalker<'a> {
    /// Port of `checkWellFormedRecursionWalker`.
    fn node(&mut self, node: NodeRef<'a>) -> Result<(), ParseError> {
        let save_context = self.context;
        match node {
            NodeRef::RangeVar(table) => self.range_var(table),
            NodeRef::SelectStmt(statement) => self.select(statement),
            NodeRef::JoinExpr(join) => {
                let outer = |walker: &mut Self| {
                    if save_context == RecursionContext::Ok {
                        walker.context = RecursionContext::OuterJoin;
                    }
                };
                match join.jointype() {
                    JoinType::JoinInner => {
                        self.walk(join.larg())?;
                        self.walk(join.rarg())?;
                    }
                    JoinType::JoinLeft => {
                        self.walk(join.larg())?;
                        outer(self);
                        self.walk(join.rarg())?;
                    }
                    JoinType::JoinFull => {
                        outer(self);
                        self.walk(join.larg())?;
                        self.walk(join.rarg())?;
                    }
                    JoinType::JoinRight => {
                        outer(self);
                        self.walk(join.larg())?;
                        self.context = save_context;
                        self.walk(join.rarg())?;
                    }
                    join_type => {
                        return Err(ParseError::internal_error(format!(
                            "unrecognized join type: {join_type:?}"
                        )));
                    }
                }
                self.context = save_context;
                self.walk(join.quals())
            }
            NodeRef::SubLink(sublink) => {
                self.context = RecursionContext::Sublink;
                self.walk(sublink.subselect())?;
                self.context = save_context;
                self.walk(sublink.testexpr())
            }
            _ => walk_node_children(node, &mut |node| self.node(node)),
        }
    }

    fn walk(&mut self, field: impl NodeField<'a>) -> Result<(), ParseError> {
        walk_children(field, &mut |node| self.node(node))
    }

    fn range_var(&mut self, table: View<'a, RangeVar>) -> Result<(), ParseError> {
        if cte_reference(table, &self.inner_withs) != Some(self.name) {
            return Ok(());
        }
        let name = self.name;
        let place = match self.context {
            RecursionContext::Ok => {
                self.self_references += 1;
                if self.self_references == 1 {
                    return Ok(());
                }
                return Err(ParseError::sqlstate(
                    ERRCODE_INVALID_RECURSION,
                    format!(
                        "recursive reference to query \"{name}\" must not appear more than once"
                    ),
                ));
            }
            RecursionContext::NonRecursiveTerm => "its non-recursive term",
            RecursionContext::Sublink => "a subquery",
            RecursionContext::OuterJoin => "an outer join",
            RecursionContext::Intersect => "INTERSECT",
            RecursionContext::Except => "EXCEPT",
        };
        Err(ParseError::sqlstate(
            ERRCODE_INVALID_RECURSION,
            format!("recursive reference to query \"{name}\" must not appear within {place}"),
        ))
    }

    /// A SelectStmt that is the `larg` or `rarg` of a set operation, or nothing.
    fn select_arm(&mut self, statement: Option<View<'a, SelectStmt>>) -> Result<(), ParseError> {
        let Some(statement) = statement else {
            return Ok(());
        };
        self.select(statement)
    }

    /// The SelectStmt case of `checkWellFormedRecursionWalker`.
    fn select(&mut self, statement: View<'a, SelectStmt>) -> Result<(), ParseError> {
        let Some(with) = statement.with_clause() else {
            return self.select_statement(statement);
        };
        let ctes = inner_ctes(with);
        let level = self.inner_withs.len();
        if with.recursive() {
            self.inner_withs
                .push(ctes.iter().map(|(name, _)| *name).collect());
            for &(_, query) in &ctes {
                self.walk(query)?;
            }
        } else {
            self.inner_withs.push(Vec::new());
            for &(name, query) in &ctes {
                self.walk(query)?;
                self.inner_withs[level].push(name);
            }
        }
        self.select_statement(statement)?;
        self.inner_withs.pop();
        Ok(())
    }

    /// Port of `checkWellFormedSelectStmt`.
    fn select_statement(&mut self, statement: View<'a, SelectStmt>) -> Result<(), ParseError> {
        let save_context = self.context;
        let operation = statement.op();
        let is_intersect = operation == SetOperation::SetopIntersect;
        if save_context != RecursionContext::Ok
            || !(is_intersect || operation == SetOperation::SetopExcept)
        {
            return walk_node_children(NodeRef::SelectStmt(statement), &mut |node| self.node(node));
        }
        let all = statement.all();
        if all {
            self.context = if is_intersect {
                RecursionContext::Intersect
            } else {
                RecursionContext::Except
            };
        }
        self.select_arm(statement.larg())?;
        if !is_intersect {
            self.context = RecursionContext::Except;
        }
        self.select_arm(statement.rarg())?;
        self.context = save_context;
        self.walk(statement.sort_clause())?;
        self.walk(statement.limit_offset())?;
        self.walk(statement.limit_count())?;
        self.walk(statement.locking_clause())?;
        Ok(())
    }
}

/// The table name when it can name a CTE being checked: unqualified, and no WITH of
/// `inner_withs` reuses it.
fn cte_reference<'a>(table: View<'a, RangeVar>, inner_withs: &[Vec<&'a str>]) -> Option<&'a str> {
    if !table.schemaname().unwrap_or_default().is_empty() {
        return None;
    }
    let name = table.relname().unwrap_or_default();
    let captured = inner_withs.iter().flatten().any(|inner| *inner == name);
    (!captured).then_some(name)
}

/// The name and query of each CTE of `with`.
fn inner_ctes(with: View<'_, WithClause>) -> Vec<(&str, Option<NodeRef<'_>>)> {
    with.ctes()
        .iter()
        .filter_map(|cte| match cte {
            Some(NodeRef::CommonTableExpr(cte)) => {
                Some((cte.ctename().unwrap_or_default(), cte.ctequery()))
            }
            _ => None,
        })
        .collect()
}

/// Writes [`walk_node_children`] for the node types that it lists, with the fields of each
/// in the order that the walk reads them. For the tests it also writes `WALK_ORDER`, the
/// same lists as names.
macro_rules! walk_order {
    ($($tag:ident: [$($field:ident),* $(,)?],)*) => {
        /// Port of `raw_expression_tree_walker`, except that it skips WITH clauses: the
        /// walkers read them themselves. It calls `visit` with each child of `node`.
        ///
        /// pg_query's version walked the JSON of a node, whose fields come in the order of
        /// their names, and SelectStmt in PostgreSQL's order. So it reads the fields of a type
        /// that it lists in the order of the list, and those of any other type in C's order,
        /// which for those types is the order of their names. The test
        /// `walk_reads_the_fields_in_the_order_of_their_names` checks this.
        fn walk_node_children<'a>(
            node: NodeRef<'a>,
            visit: &mut impl FnMut(NodeRef<'a>) -> Result<(), ParseError>,
        ) -> Result<(), ParseError> {
            match node {
                $(NodeRef::$tag(node) => {
                    $(walk_children(node.$field(), visit)?;)*
                    Ok(())
                })*
                _ => walk_in_field_order(node, visit),
            }
        }

        /// The node types that [`walk_node_children`] lists, with their fields in walk order.
        #[cfg(test)]
        const WALK_ORDER: &[(pg_ast::NodeTag, &[&str])] =
            &[$((pg_ast::NodeTag::$tag, &[$(stringify!($field)),*])),*];
    };
}

walk_order! {
    // The fields of a SelectStmt that hold expressions and clauses, in PostgreSQL's walk
    // order, which decides the error of a query with two faults, then the terms of a set
    // operation (`larg`, `rarg`). The other fields are `with_clause`, the set operation
    // (`op`, `all`), and the flags `group_distinct` and `limit_option`.
    SelectStmt: [
        distinct_clause,
        into_clause,
        target_list,
        from_clause,
        where_clause,
        group_clause,
        having_clause,
        window_clause,
        values_lists,
        sort_clause,
        limit_offset,
        limit_count,
        locking_clause,
        larg,
        rarg,
    ],
    // The other types whose fields in C come in an order other than the order of their names
    // and that a query can hold. A data-modifying statement has no `with_clause` here.
    AExpr: [lexpr, name, rexpr],
    ColumnDef: [
        coll_clause,
        constraints,
        cooked_default,
        fdwoptions,
        identity_sequence,
        raw_default,
        type_name,
    ],
    CommonTableExpr: [
        aliascolnames,
        ctecolcollations,
        ctecolnames,
        ctecoltypes,
        ctecoltypmods,
        ctequery,
        cycle_clause,
        search_clause,
    ],
    CtecycleClause: [cycle_col_list, cycle_mark_default, cycle_mark_value],
    DeleteStmt: [relation, returning_clause, using_clause, where_clause],
    FuncCall: [agg_filter, agg_order, args, funcname, over],
    GroupingFunc: [args, cols, refs],
    IndexElem: [collation, expr, opclass, opclassopts],
    InsertStmt: [cols, on_conflict_clause, relation, returning_clause, select_stmt],
    IntoClause: [col_names, options, rel, view_query],
    JoinExpr: [alias, join_using_alias, larg, quals, rarg, using_clause],
    JsonAggConstructor: [agg_filter, agg_order, output, over],
    JsonArrayAgg: [arg, constructor],
    JsonArrayQueryConstructor: [format, output, query],
    JsonFuncExpr: [context_item, on_empty, on_error, output, passing, pathspec],
    JsonObjectAgg: [arg, constructor],
    JsonOutput: [returning, type_name],
    JsonTable: [alias, columns, context_item, on_error, passing, pathspec],
    JsonTableColumn: [columns, format, on_empty, on_error, pathspec, type_name],
    JsonValueExpr: [format, formatted_expr, raw_expr],
    MergeStmt: [
        join_condition,
        merge_when_clauses,
        relation,
        returning_clause,
        source_relation,
    ],
    RangeFunction: [alias, coldeflist, functions],
    RangeSubselect: [alias, subquery],
    RangeTableFunc: [alias, columns, docexpr, namespaces, rowexpr],
    RangeTableFuncCol: [coldefexpr, colexpr, type_name],
    RangeTableSample: [args, method, relation, repeatable],
    ReturningClause: [exprs, options],
    SubLink: [oper_name, subselect, testexpr],
    TypeName: [array_bounds, names, typmods],
    UpdateStmt: [from_clause, relation, returning_clause, target_list, where_clause],
    WindowDef: [end_offset, order_clause, partition_clause, start_offset],
    XmlExpr: [arg_names, args, named_args],
}

/// Calls `visit` with each node in `field`: a node, a list of nodes, or nothing.
fn walk_children<'a>(
    field: impl NodeField<'a>,
    visit: &mut impl FnMut(NodeRef<'a>) -> Result<(), ParseError>,
) -> Result<(), ParseError> {
    field.nodes().try_for_each(visit)
}

/// A field that holds nodes: a `Node *` field, a field that points to a node of one type, or
/// a list.
trait NodeField<'a> {
    /// The nodes of the field, in order. A NULL is no node.
    fn nodes(self) -> impl Iterator<Item = NodeRef<'a>>;
}

impl<'a> NodeField<'a> for Option<NodeRef<'a>> {
    fn nodes(self) -> impl Iterator<Item = NodeRef<'a>> {
        self.into_iter()
    }
}

impl<'a, T> NodeField<'a> for Option<View<'a, T>>
where
    NodeRef<'a>: From<View<'a, T>>,
{
    fn nodes(self) -> impl Iterator<Item = NodeRef<'a>> {
        self.into_iter().map(NodeRef::from)
    }
}

impl<'a> NodeField<'a> for ListRef<'a> {
    fn nodes(self) -> impl Iterator<Item = NodeRef<'a>> {
        self.into_iter().flatten()
    }
}

/// Calls `visit` with each child of `node`, in the order of the fields in C.
fn walk_in_field_order<'a>(
    node: NodeRef<'a>,
    visit: &mut impl FnMut(NodeRef<'a>) -> Result<(), ParseError>,
) -> Result<(), ParseError> {
    let ast = node.ast();
    let mut children = Vec::new();
    pg_ast::walk::for_each_child(ast, node.id(), &mut |child| match child {
        Child::Node(id) => children.push(Some(id)),
        Child::List(list) => children.extend_from_slice(ast.lists().items(list)),
    });
    children
        .into_iter()
        .flatten()
        .filter_map(|id| ast.view(id))
        .try_for_each(visit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pg_ast::meta::{FieldKind, NodeMeta};
    use pg_ast::{NodeTag, NODES};

    /// The data-modifying statements and SELECT: the node types that have a WITH clause.
    const STATEMENTS_WITH_WITH: [NodeTag; 5] = [
        NodeTag::SelectStmt,
        NodeTag::InsertStmt,
        NodeTag::UpdateStmt,
        NodeTag::DeleteStmt,
        NodeTag::MergeStmt,
    ];

    /// The node types other than statements that a query cannot hold, because only a
    /// statement other than SELECT, INSERT, UPDATE, DELETE and MERGE holds them, or only the
    /// analyzed tree.
    const NOT_IN_A_QUERY: [&str; 9] = [
        "AlterTableCmd",
        "Constraint",
        "CreateOpClassItem",
        "ObjectWithArgs",
        "OnConflictExpr",
        "PartitionCmd",
        "PartitionElem",
        "PublicationTable",
        "Query",
    ];

    fn field_names(node: &NodeMeta) -> BTreeSet<&'static str> {
        node.fields.iter().map(|field| field.rust_name).collect()
    }

    /// The fields of `node` that hold nodes, in C order.
    fn children(node: &NodeMeta) -> Vec<&'static str> {
        node.fields
            .iter()
            .filter(|field| {
                matches!(
                    field.kind,
                    FieldKind::Node | FieldKind::NodeOf(_) | FieldKind::List
                )
            })
            .map(|field| field.rust_name)
            .collect()
    }

    fn walk_order(tag: NodeTag) -> Option<&'static [&'static str]> {
        WALK_ORDER
            .iter()
            .find(|(listed, _)| *listed == tag)
            .map(|(_, fields)| *fields)
    }

    /// The walkers read the fields of SelectStmt, WithClause, CommonTableExpr, RangeVar,
    /// JoinExpr and SubLink by name, through pg_ast's views, so a field that a new version
    /// renames does not compile. A new field of SelectStmt must get a place in the walk
    /// order.
    #[test]
    fn walkers_read_fields_that_the_parse_tree_has() {
        let mut select_fields = field_names(NodeTag::SelectStmt.meta());
        for field in ["with_clause", "op", "all", "group_distinct", "limit_option"] {
            assert!(select_fields.remove(field), "no field {field}");
        }
        let select_order = walk_order(NodeTag::SelectStmt).expect("SelectStmt has a walk order");
        assert_eq!(select_fields, select_order.iter().copied().collect());
        assert_eq!(select_order[select_order.len() - 2..], ["larg", "rarg"]);
        for tag in STATEMENTS_WITH_WITH {
            assert!(
                field_names(tag.meta()).contains("with_clause"),
                "no WITH clause in {tag:?}"
            );
        }
    }

    /// The JSON of pg_query's trees lists the fields of a node in the order of their names,
    /// and pg_query's field names are pg_ast's. The walk reads them in that order: in the
    /// order of `WALK_ORDER` for the types that it lists, and in C order for the others.
    #[test]
    fn walk_reads_the_fields_in_the_order_of_their_names() {
        for &(tag, fields) in WALK_ORDER {
            let mut expected = children(tag.meta());
            if STATEMENTS_WITH_WITH.contains(&tag) {
                expected.retain(|field| *field != "with_clause");
            }
            if tag == NodeTag::SelectStmt {
                // walkers_read_fields_that_the_parse_tree_has checks its fields.
                continue;
            }
            expected.sort_unstable();
            assert_eq!(fields, expected, "the walk order of {tag:?}");
        }
        for node in &NODES {
            if walk_order(node.tag).is_some() {
                continue;
            }
            let fields = children(node);
            assert!(
                !fields.contains(&"with_clause"),
                "the walk does not skip the WITH clause of {}",
                node.rust_name
            );
            let mut sorted = fields.clone();
            sorted.sort_unstable();
            let in_a_query =
                !node.rust_name.ends_with("Stmt") && !NOT_IN_A_QUERY.contains(&node.rust_name);
            assert!(
                !in_a_query || fields == sorted,
                "the walk reads the fields of {} in C order, not in the order of their names: \
                 list it in walk_order!",
                node.rust_name
            );
        }
    }
}
