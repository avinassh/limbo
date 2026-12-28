//! Edits the stored text of a user table, a PostgreSQL `CREATE TABLE` statement.
//! An `ALTER TABLE` edits the parse tree of that text, and pg-deparse prints the new text.

use pg_ast::view::{ListRef, NodeRef, View};
use pg_ast::{
    AlterTableType, Ast, ConstrType, Constraint, CreateStmt, Id, IndexStmt, NodeId, RangeVar,
    RawStmt, StrId,
};

use crate::policy_condition::for_each_node;
use crate::translator::{bare_table_name, built, string_value};
use crate::{parse_stored_table, ParseError};

/// The stored table text after an `ALTER TABLE` with one `ADD COLUMN`, `DROP COLUMN` or
/// `ADD CONSTRAINT`. New columns and constraints keep the session's spelling.
pub fn alter_stored_table(stored: &str, statement: &str) -> Result<String, ParseError> {
    // The stored text is parsed alone first, for its own errors. Then it is known to end
    // between two tokens, so the text below cannot join a token of it to the `;` after it.
    stored_create_table(stored)?;
    // The definition moves from the ALTER TABLE into the tree of the CREATE TABLE, and a
    // tree holds only nodes of its own arena. So the two texts are parsed as one.
    let parsed = match parse_stored_table(&format!("{stored}\n;\n{statement}")) {
        Ok(parsed) => parsed,
        Err(error) => {
            // The parse of the statement alone gives the error with a position in its text.
            parse_stored_table(statement)?;
            return Err(error);
        }
    };
    // The statements of `stored` start before its end, and those of `statement` after it.
    let (created, altered): (Vec<_>, Vec<_>) = parsed.statements().partition(|raw| {
        usize::try_from(raw.stmt_location()).is_ok_and(|start| start < stored.len())
    });
    let create = create_table_statement(&created, stored)?;
    let cmd = match altered.as_slice() {
        [raw] => match raw.stmt() {
            Some(NodeRef::AlterTableStmt(alter)) => {
                match alter.cmds().iter().collect::<Vec<_>>().as_slice() {
                    [Some(NodeRef::AlterTableCmd(cmd))] => Some(*cmd),
                    _ => None,
                }
            }
            _ => None,
        },
        _ => None,
    };
    let Some(cmd) = cmd else {
        return Err(ParseError::internal_error(format!(
            "the change of a stored table is not one ALTER TABLE command: {statement}"
        )));
    };
    // The changes go to a copy of the arena: the parse may only be read.
    let mut tree = create.ast().clone();
    match cmd.subtype() {
        AlterTableType::AtAddColumn | AlterTableType::AtAddConstraint => {
            let Some(definition) = cmd.def() else {
                return Err(ParseError::internal_error(
                    "ALTER TABLE ADD has no definition",
                ));
            };
            let elements = tree.get(create.id()).table_elts;
            let elements = tree
                .lists_mut()
                .lappend(elements, Some(definition.id()))
                .map_err(list_too_long)?;
            tree.get_mut(create.id()).table_elts = elements;
        }
        AlterTableType::AtDropColumn => {
            let name = cmd.name().unwrap_or_default();
            let elements = create.table_elts();
            let kept: Vec<_> = elements
                .iter()
                .filter(|element| match element {
                    Some(NodeRef::ColumnDef(column)) => {
                        column.colname().unwrap_or_default() != name
                    }
                    // PostgreSQL drops a foreign key with one of its columns.
                    Some(NodeRef::Constraint(constraint)) => {
                        constraint.contype() != ConstrType::ConstrForeign
                            || !constraint
                                .fk_attrs()
                                .iter()
                                .any(|key| key.and_then(string_value) == Some(name))
                    }
                    _ => true,
                })
                .map(|element| element.map(NodeRef::id))
                .collect();
            if kept.len() == elements.len() {
                return Err(ParseError::internal_error(format!(
                    "the stored text of the table has no column \"{name}\""
                )));
            }
            let kept = tree.lists_mut().new_list(&kept).map_err(list_too_long)?;
            tree.get_mut(create.id()).table_elts = kept;
        }
        _ => {
            return Err(ParseError::not_supported(
                "this ALTER TABLE command for the stored text of a table",
            ))
        }
    }
    print_create_table(&tree, create.id())
}

/// The stored text after the table `from` is renamed to `to`. None when `stored` names
/// neither that table nor a foreign key to it.
pub fn rename_table_in_stored_table(
    stored: &str,
    from: &str,
    to: &str,
) -> Result<Option<String>, ParseError> {
    let (mut tree, create) = stored_create_table(stored)?;
    let statement = built(&tree, create)?;
    let renames = |table: View<'_, RangeVar>| {
        table.schemaname().unwrap_or_default().is_empty()
            && table.relname().unwrap_or_default() == from
    };
    let is_renamed_table = statement.relation().is_some_and(renames);
    let mut tables: Vec<_> = statement
        .relation()
        .filter(|table| renames(*table))
        .map(View::id)
        .into_iter()
        .collect();
    for_each_constraint(statement.table_elts(), &mut |constraint| {
        tables.extend(
            constraint
                .pktable()
                .filter(|table| renames(*table))
                .map(View::id),
        );
    });
    let mut qualifiers = Vec::new();
    if is_renamed_table {
        for_each_column_ref(statement, &mut |fields| {
            if let [.., Some(table), _column] = fields.ids() {
                qualifiers.push(*table);
            }
        })?;
    }
    let changed = !tables.is_empty();
    if changed {
        let to = push_name(&mut tree, to)?;
        for table in tables {
            tree.get_mut(table).relname = Some(to);
        }
    }
    // An expression can qualify a column with the old table name: `t.a`.
    let (from, to) = (bare_table_name(from), bare_table_name(to));
    for table in qualifiers {
        rename_it(&mut tree, table, from, to)?;
    }
    changed
        .then(|| print_create_table(&tree, create))
        .transpose()
}

/// The stored text after column `from` of `table` is renamed to `to`. None when `stored`
/// names neither that column nor a foreign key to it.
pub fn rename_column_in_stored_table(
    stored: &str,
    table: &str,
    from: &str,
    to: &str,
) -> Result<Option<String>, ParseError> {
    let (mut tree, create) = stored_create_table(stored)?;
    // The checks read this copy, and the changes go to `tree`.
    let before = tree.clone();
    let statement = built(&before, create)?;
    let names_table = |relation: View<'_, RangeVar>| {
        relation.schemaname().unwrap_or_default().is_empty()
            && relation.relname().unwrap_or_default() == table
    };
    // The string nodes that name a column, which take the new name if it is `from`.
    let mut columns = Vec::new();
    if statement.relation().is_some_and(names_table) {
        for element in statement.table_elts().iter().flatten() {
            if let NodeRef::ColumnDef(column) = element {
                if column.colname().unwrap_or_default() == from {
                    let to = push_name(&mut tree, to)?;
                    tree.get_mut(column.id()).colname = Some(to);
                }
            }
        }
        for_each_constraint(statement.table_elts(), &mut |constraint| {
            let own_columns = constraint
                .keys()
                .iter()
                .chain(constraint.including())
                .chain(constraint.fk_attrs())
                .chain(constraint.fk_del_set_cols());
            columns.extend(own_columns.flatten().map(NodeRef::id));
        });
        // A qualified column name can only name this table.
        for_each_column_ref(statement, &mut |fields| {
            columns.extend(fields.ids().last().copied().flatten());
        })?;
    }
    for_each_constraint(statement.table_elts(), &mut |constraint| {
        if constraint.pktable().is_some_and(names_table) {
            columns.extend(constraint.pk_attrs().iter().flatten().map(NodeRef::id));
        }
    });
    for column in columns {
        rename_it(&mut tree, column, from, to)?;
    }
    (!pg_ast::walk::equal_exact(&before, create.node(), &tree, create.node()))
        .then(|| print_create_table(&tree, create))
        .transpose()
}

/// An unqualified function call in an expression of a table statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnqualifiedCall {
    /// Byte offset of the function name in the statement.
    pub location: usize,
    pub name: String,
    pub args: usize,
}

/// The unqualified function calls in the stored expressions of a CREATE TABLE, ALTER TABLE
/// ADD, CREATE INDEX or CREATE POLICY statement.
/// Refuses an expression with a part that the walk does not read, so no call is missed.
pub fn unqualified_calls_of_table_statement(
    statement: &str,
) -> Result<Vec<UnqualifiedCall>, ParseError> {
    let parsed = crate::parse(statement)?;
    let statements: Vec<_> = parsed.statements().collect();
    let node = match statements.as_slice() {
        [raw] => raw.stmt(),
        _ => None,
    };
    let mut calls = Vec::new();
    let mut result = Ok(());
    let mut read = |expression: NodeRef<'_>, reads_subqueries: bool| {
        let mut has_unread_part = false;
        let walked = for_each_node(expression, &mut |node| match node {
            NodeRef::FuncCall(call) => {
                has_unread_part |= call.over().is_some();
                let names = call.funcname();
                if names.len() == 1 {
                    calls.push(UnqualifiedCall {
                        location: usize::try_from(call.location())
                            .expect("a function call has the place of its name"),
                        name: names
                            .first()
                            .flatten()
                            .and_then(string_value)
                            .expect("a part of a function name is a string")
                            .to_string(),
                        args: call.args().len(),
                    });
                }
            }
            NodeRef::SubLink(_) => has_unread_part |= !reads_subqueries,
            NodeRef::SelectStmt(select) => {
                has_unread_part |= !select.from_clause().is_empty()
                    || select.with_clause().is_some()
                    || !select.window_clause().is_empty();
            }
            _ => {}
        });
        let walked = walked.and_then(|()| match has_unread_part {
            true => Err(ParseError::not_supported(
                "this expression in a stored definition",
            )),
            false => Ok(()),
        });
        if result.is_ok() {
            result = walked;
        }
    };
    match node {
        Some(NodeRef::CreateStmt(create)) => {
            for_each_constraint(create.table_elts(), &mut |constraint| {
                if let Some(expression) = constraint.raw_expr() {
                    read(expression, false);
                }
            });
        }
        Some(NodeRef::AlterTableStmt(alter)) => {
            let definitions = alter.cmds().iter().map(|cmd| match cmd {
                Some(NodeRef::AlterTableCmd(cmd)) => cmd.def(),
                _ => None,
            });
            for_each_constraint(definitions, &mut |constraint| {
                if let Some(expression) = constraint.raw_expr() {
                    read(expression, false);
                }
            });
        }
        Some(NodeRef::IndexStmt(index)) => {
            for key in index.index_params().iter().flatten() {
                if let NodeRef::IndexElem(key) = key {
                    if let Some(expression) = key.expr() {
                        read(expression, false);
                    }
                }
            }
            if let Some(predicate) = index.where_clause() {
                read(predicate, false);
            }
        }
        Some(NodeRef::CreatePolicyStmt(policy)) => {
            for condition in [policy.qual(), policy.with_check()].into_iter().flatten() {
                read(condition, true);
            }
        }
        _ => {}
    }
    result.map(|()| calls)
}

/// Parses the stored text of a table as its `CREATE TABLE` statement. The tree is a copy
/// of the arena of the parse, which the caller can change.
fn stored_create_table(stored: &str) -> Result<(Ast, Id<CreateStmt>), ParseError> {
    let parsed = parse_stored_table(stored)?;
    let statements: Vec<_> = parsed.statements().collect();
    let create = create_table_statement(&statements, stored)?;
    Ok((create.ast().clone(), create.id()))
}

/// The one CREATE TABLE statement of `statements`, which are parsed from the stored text
/// `stored` of a table.
fn create_table_statement<'a>(
    statements: &[View<'a, RawStmt>],
    stored: &str,
) -> Result<View<'a, CreateStmt>, ParseError> {
    match statements {
        [raw] => match raw.stmt() {
            Some(NodeRef::CreateStmt(create)) => Some(create),
            _ => None,
        },
        _ => None,
    }
    .ok_or_else(|| {
        ParseError::internal_error(format!(
            "the stored text of a table is not one CREATE TABLE statement: {stored}"
        ))
    })
}

/// Removes each UNIQUE constraint with exactly the PRIMARY KEY columns, as PostgreSQL does.
/// Returns whether it removed one. Call it only on a statement, never on stored text: there
/// such a constraint came from ALTER TABLE and is a separate constraint.
pub(crate) fn merge_unique_with_primary_key(
    tree: &mut Ast,
    create: Id<CreateStmt>,
) -> Result<bool, ParseError> {
    let statement = built(tree, create)?;
    let columns_of = |constraint: View<'_, Constraint>| -> Vec<String> {
        constraint
            .keys()
            .iter()
            .filter_map(|key| key.and_then(string_value).map(str::to_string))
            .collect()
    };
    // A column constraint has no column list: its column is the key.
    let mut key: Option<Vec<String>> = None;
    for element in statement.table_elts() {
        match element {
            Some(NodeRef::Constraint(constraint))
                if constraint.contype() == ConstrType::ConstrPrimary =>
            {
                key = Some(columns_of(constraint));
            }
            Some(NodeRef::ColumnDef(column)) => {
                let is_key = column.constraints().iter().any(|constraint| {
                    matches!(constraint, Some(NodeRef::Constraint(constraint))
                        if constraint.contype() == ConstrType::ConstrPrimary)
                });
                if is_key {
                    key = Some(vec![column.colname().unwrap_or_default().to_string()]);
                }
            }
            _ => {}
        }
    }
    let Some(key) = key else {
        return Ok(false);
    };
    // PostgreSQL merges only equal indexes: no INCLUDE, not deferrable, NULLs distinct.
    let has_the_index_of_the_key = |constraint: View<'_, Constraint>| {
        constraint.contype() == ConstrType::ConstrUnique
            && constraint.including().is_empty()
            && !constraint.nulls_not_distinct()
            && !constraint.deferrable()
            && !constraint.initdeferred()
    };
    let mut removed = false;
    // The first name that a removed constraint has.
    let mut name: Option<StrId> = None;
    let mut take = |constraint: View<'_, Constraint>| {
        removed = true;
        if name.is_none() && !constraint.conname().unwrap_or_default().is_empty() {
            name = constraint.ast().get(constraint.id()).conname;
        }
    };
    // The views read `tree`. So the loop finds the changes, and the code after the loop
    // makes them.
    let elements = statement.table_elts();
    let mut kept = Vec::with_capacity(elements.len());
    let mut changed_columns = Vec::new();
    for element in elements {
        match element {
            Some(NodeRef::Constraint(constraint))
                if has_the_index_of_the_key(constraint) && columns_of(constraint) == key =>
            {
                take(constraint);
                continue;
            }
            Some(NodeRef::ColumnDef(column))
                if key.as_slice() == [column.colname().unwrap_or_default()] =>
            {
                // DEFERRABLE and INITIALLY DEFERRED are nodes after their constraint, and
                // keep it. NOT DEFERRABLE and INITIALLY IMMEDIATE change nothing and go with it.
                let attribute = |node: Option<&Option<NodeRef<'_>>>| match node {
                    Some(Some(NodeRef::Constraint(constraint))) => Some(constraint.contype()),
                    _ => None,
                };
                let mut constraints: Vec<_> = column.constraints().iter().collect();
                let count = constraints.len();
                let mut position = 0;
                while position < constraints.len() {
                    let unique = matches!(constraints[position],
                    Some(NodeRef::Constraint(constraint)) if has_the_index_of_the_key(constraint));
                    let mut end = position + 1;
                    while matches!(
                        attribute(constraints.get(end)),
                        Some(ConstrType::ConstrAttrNotDeferrable | ConstrType::ConstrAttrImmediate)
                    ) {
                        end += 1;
                    }
                    let deferrable = matches!(
                        attribute(constraints.get(end)),
                        Some(ConstrType::ConstrAttrDeferrable | ConstrType::ConstrAttrDeferred)
                    );
                    if !unique || deferrable {
                        position += 1;
                        continue;
                    }
                    if let Some(NodeRef::Constraint(constraint)) = constraints[position] {
                        take(constraint);
                    }
                    constraints.drain(position..end);
                }
                if constraints.len() != count {
                    let constraints: Vec<_> = constraints
                        .into_iter()
                        .map(|constraint| constraint.map(NodeRef::id))
                        .collect();
                    changed_columns.push((column.id(), constraints));
                }
            }
            _ => {}
        }
        kept.push(element.map(NodeRef::id));
    }
    if kept.len() != elements.len() {
        let kept = tree.lists_mut().new_list(&kept).map_err(list_too_long)?;
        tree.get_mut(create).table_elts = kept;
    }
    for (column, constraints) in changed_columns {
        let constraints = tree
            .lists_mut()
            .new_list(&constraints)
            .map_err(list_too_long)?;
        tree.get_mut(column).constraints = constraints;
    }
    let Some(name) = name else {
        return Ok(removed);
    };
    let mut unnamed = Vec::new();
    for_each_constraint(built(tree, create)?.table_elts(), &mut |constraint| {
        if constraint.contype() == ConstrType::ConstrPrimary
            && constraint.conname().unwrap_or_default().is_empty()
        {
            unnamed.push(constraint.id());
        }
    });
    for constraint in unnamed {
        tree.get_mut(constraint).conname = Some(name);
    }
    Ok(removed)
}

pub(crate) fn print_create_table(tree: &Ast, create: Id<CreateStmt>) -> Result<String, ParseError> {
    deparse_with_long_names(tree, create.node(), |error| {
        ParseError::not_supported(format!("this table definition: {error}"))
    })
}

/// Prints the statement `statement` of `tree` with pg-deparse, and maps a refusal of
/// pg-deparse with `refused`.
///
/// pg-deparse refuses a name of NAMEDATALEN (64) bytes or more, which PostgreSQL cannot
/// hold. Core's names of tables and indexes can be longer ([crate::names::is_mangled_name]):
/// the parse truncates them, and [crate::restore_engine_name] and
/// [crate::parse_stored_index] put them back. So the statement is printed from a copy of
/// the arena in which each such name is a short placeholder, and then each placeholder in
/// the text is replaced by its name.
pub(crate) fn deparse_with_long_names(
    tree: &Ast,
    statement: NodeId,
    refused: impl FnOnce(pg_deparse::DeparseError) -> ParseError,
) -> Result<String, ParseError> {
    let root = tree
        .view(statement)
        .ok_or_else(|| ParseError::internal_error("a node missing from its tree"))?;
    // Each long name once, and each field that holds one, with the number of its name.
    let mut names: Vec<&str> = Vec::new();
    let mut fields = Vec::new();
    for node in root.descendants() {
        let (field, name) = match node {
            NodeRef::RangeVar(table) => (NameField::Relname(table.id()), table.relname()),
            NodeRef::IndexStmt(index) => (NameField::Idxname(index.id()), index.idxname()),
            _ => continue,
        };
        let Some(name) = name.filter(|name| name.len() >= pg_lexer::NAMEDATALEN) else {
            continue;
        };
        let number = match names.iter().position(|known| *known == name) {
            Some(number) => number,
            None => {
                names.push(name);
                names.len() - 1
            }
        };
        fields.push((field, number));
    }
    if fields.is_empty() {
        return pg_deparse::deparse_stmt(tree, statement).map_err(refused);
    }
    // pg-deparse prints a placeholder bare, because it is in lower case and not a keyword.
    // The text must hold a placeholder only where it stands for its name, so the
    // placeholders start with a text that neither the source nor a string of the tree holds.
    let strings: Vec<&str> = (1..=tree.strs().len())
        .filter_map(|raw| u32::try_from(raw).ok().and_then(StrId::from_raw))
        .map(|id| tree.strs().get(id))
        .chain([tree.source()])
        .collect();
    let mut attempt = 0_usize;
    let prefix = loop {
        let prefix = format!("turso_long_name_{attempt}_");
        if !strings.iter().any(|text| text.contains(&prefix)) {
            break prefix;
        }
        attempt += 1;
    };
    // The numbers have the same width, so that no placeholder holds another.
    let width = names.len().to_string().len();
    let placeholders: Vec<String> = (0..names.len())
        .map(|number| format!("{prefix}{number:0width$}"))
        .collect();
    let mut copy = tree.clone();
    let mut ids = Vec::with_capacity(placeholders.len());
    for placeholder in &placeholders {
        ids.push(push_name(&mut copy, placeholder)?);
    }
    for &(field, number) in &fields {
        let placeholder = Some(ids[number]);
        match field {
            NameField::Relname(table) => copy.get_mut(table).relname = placeholder,
            NameField::Idxname(index) => copy.get_mut(index).idxname = placeholder,
        }
    }
    let mut text = pg_deparse::deparse_stmt(&copy, statement).map_err(refused)?;
    for (number, placeholder) in placeholders.iter().enumerate() {
        let put_in = fields.iter().filter(|&&(_, of)| of == number).count();
        let printed = text.matches(placeholder.as_str()).count();
        if printed != put_in {
            return Err(ParseError::internal_error(format!(
                "the text of a statement has the placeholder {placeholder} of a long name \
                 {printed} times, not {put_in} times"
            )));
        }
    }
    for (placeholder, name) in placeholders.iter().zip(names) {
        text = text.replace(placeholder.as_str(), &crate::quote_identifier(name));
    }
    Ok(text)
}

/// A name field that can hold one of core's long names.
#[derive(Clone, Copy)]
enum NameField {
    /// The name of a table.
    Relname(Id<RangeVar>),
    /// The name of an index.
    Idxname(Id<IndexStmt>),
}

/// Calls `visit` with each table and column constraint of `elements`.
fn for_each_constraint<'a>(
    elements: impl IntoIterator<Item = Option<NodeRef<'a>>>,
    visit: &mut impl FnMut(View<'a, Constraint>),
) {
    for element in elements {
        match element {
            Some(NodeRef::Constraint(constraint)) => visit(constraint),
            Some(NodeRef::ColumnDef(column)) => {
                for constraint in column.constraints().iter().flatten() {
                    if let NodeRef::Constraint(constraint) = constraint {
                        visit(constraint);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Calls `visit` with the name parts of each column ref in a default, CHECK or generated
/// expression. Refuses an unknown node, because a name in it would not be renamed.
fn for_each_column_ref<'a>(
    create: View<'a, CreateStmt>,
    visit: &mut impl FnMut(ListRef<'a>),
) -> Result<(), ParseError> {
    let mut result = Ok(());
    for_each_constraint(create.table_elts(), &mut |constraint| {
        let expressions = constraint
            .raw_expr()
            .into_iter()
            .chain(constraint.where_clause());
        for expression in expressions {
            let walked = for_each_node(expression, &mut |node| {
                if let NodeRef::ColumnRef(column) = node {
                    visit(column.fields());
                }
            });
            if result.is_ok() {
                result = walked;
            }
        }
    });
    result
}

/// Renames the string node `node` to `to` if it is `from`.
pub(crate) fn rename_it(
    tree: &mut Ast,
    node: NodeId,
    from: &str,
    to: &str,
) -> Result<(), ParseError> {
    let string = match tree.view(node) {
        Some(NodeRef::String(string)) if string.sval() == from => string.id(),
        _ => return Ok(()),
    };
    let to = push_name(tree, to)?;
    tree.get_mut(string).sval = to;
    Ok(())
}

/// Adds the name `name` to the strings of `tree`.
pub(crate) fn push_name(tree: &mut Ast, name: &str) -> Result<StrId, ParseError> {
    tree.strs_mut()
        .push(name)
        .map_err(|_| ParseError::internal_error("out of memory for names"))
}

/// The error for a list that pg-ast refuses to make
/// (`pg_ast::ListTooLong`): a list of more than 2^26 cells, or a copy of
/// more than 2^26 - 3, for which PostgreSQL's list.c asks mcxt.c for more
/// than `MaxAllocSize`. It is mcxt.c's error, XX000 "invalid memory alloc
/// request size 1073741824", as it is when the parse builds such a list.
/// Only a statement of 134 MB or more has a list that long.
fn list_too_long(e: pg_ast::ListTooLong) -> ParseError {
    ParseError::internal_error(pg_lexer::diag::memory_context_size_failure(e.request).message)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "__turso_ns2200_t";

    /// The text that the schema stores for `sql`, which creates `t`.
    fn stored(sql: &str) -> String {
        crate::name_create_table(sql, T).unwrap()
    }

    #[test]
    fn stored_text_has_no_unique_constraint_on_the_columns_of_the_key() {
        // The key takes the name of the first constraint that has one.
        assert_eq!(
            stored("CREATE TABLE t (id int PRIMARY KEY UNIQUE)"),
            format!("CREATE TABLE {T} (id pg_catalog.int4 PRIMARY KEY)")
        );
        assert_eq!(
            stored("CREATE TABLE t (a int8 PRIMARY KEY CONSTRAINT uq UNIQUE NOT DEFERRABLE)"),
            format!("CREATE TABLE {T} (a int8 CONSTRAINT uq PRIMARY KEY)")
        );
        assert_eq!(
            stored(
                "CREATE TABLE s.t (a int, b int, UNIQUE (a, b), CONSTRAINT u1 UNIQUE (a, b), \
                 CONSTRAINT u2 UNIQUE (a, b), PRIMARY KEY (a, b), UNIQUE (b, a))"
            ),
            format!(
                "CREATE TABLE {T} (a pg_catalog.int4, b pg_catalog.int4, \
                 CONSTRAINT u1 PRIMARY KEY (a, b), UNIQUE (b, a))"
            )
        );
        assert_eq!(
            stored("CREATE TABLE t (a int CONSTRAINT pk PRIMARY KEY, CONSTRAINT u UNIQUE (a))"),
            format!("CREATE TABLE {T} (a pg_catalog.int4 CONSTRAINT pk PRIMARY KEY)")
        );
        // A statement with no such constraint keeps its text.
        for sql in [
            "CREATE TABLE t (a int  PRIMARY KEY, b int UNIQUE, UNIQUE (b, a))",
            "CREATE TABLE t (a int UNIQUE, UNIQUE (a))",
            // Each of these indexes differs from the key's index, so the constraint stays.
            "CREATE TABLE t (a int PRIMARY KEY UNIQUE DEFERRABLE)",
            "CREATE TABLE t (a int PRIMARY KEY, UNIQUE (a) DEFERRABLE)",
            "CREATE TABLE t (a int PRIMARY KEY, UNIQUE NULLS NOT DISTINCT (a))",
            "CREATE TABLE t (a int PRIMARY KEY, b int, UNIQUE (a) INCLUDE (b))",
        ] {
            assert_eq!(
                stored(sql),
                sql.replacen(" t ", &format!(" {T} "), 1),
                "{sql}"
            );
        }
    }

    #[test]
    fn stored_text_keeps_a_unique_constraint_that_alter_table_adds_on_the_key() {
        let stored = alter_stored_table(
            &stored("CREATE TABLE t (id int CONSTRAINT t_pkey PRIMARY KEY)"),
            &format!("ALTER TABLE {T} ADD CONSTRAINT t_id_key UNIQUE (id)"),
        )
        .unwrap();
        assert_eq!(
            stored,
            format!(
                "CREATE TABLE {T} (id pg_catalog.int4 CONSTRAINT t_pkey PRIMARY KEY, \
                 CONSTRAINT t_id_key UNIQUE (id))"
            )
        );
        let translate = |translator: crate::translator::PostgreSQLTranslator| {
            let parsed = parse_stored_table(&stored).unwrap();
            let turso_ast::Stmt::CreateTable {
                body: turso_ast::CreateTableBody::ColumnsAndConstraints { constraints, .. },
                ..
            } = translator.translate(&parsed).unwrap()
            else {
                panic!("the stored text is not a CREATE TABLE statement");
            };
            constraints.len()
        };
        // The schema load keeps the constraint. A statement with this text drops it.
        assert_eq!(translate(crate::translator::PostgreSQLTranslator::new()), 1);
        assert_eq!(
            translate(
                crate::translator::PostgreSQLTranslator::new()
                    .with_unique_merged_into_primary_key()
            ),
            0
        );
    }

    #[test]
    fn add_column_and_add_constraint_go_to_the_end_of_the_table() {
        let stored = format!("CREATE TABLE {T} (id int PRIMARY KEY, name text)");
        let stored = alter_stored_table(
            &stored,
            "ALTER TABLE t ADD COLUMN price numeric(10,2) CHECK (price > 0)",
        )
        .unwrap();
        assert_eq!(
            stored,
            format!(
                "CREATE TABLE {T} (id pg_catalog.int4 PRIMARY KEY, name text, \
                 price pg_catalog.numeric(10, 2) CHECK (price > 0))"
            )
        );
        let stored = alter_stored_table(
            &stored,
            "ALTER TABLE t ADD CONSTRAINT t_name_key UNIQUE (name)",
        )
        .unwrap();
        assert_eq!(
            stored,
            format!(
                "CREATE TABLE {T} (id pg_catalog.int4 PRIMARY KEY, name text, \
                 price pg_catalog.numeric(10, 2) CHECK (price > 0), \
                 CONSTRAINT t_name_key UNIQUE (name))"
            )
        );
    }

    #[test]
    fn drop_column_takes_the_column_and_its_foreign_keys() {
        let stored = format!(
            "CREATE TABLE {T} (id int, p int CHECK (p > 0), q int, \
             FOREIGN KEY (p) REFERENCES __turso_ns2200_parent (id), CHECK (q > 0))"
        );
        assert_eq!(
            alter_stored_table(&stored, "ALTER TABLE t DROP COLUMN p").unwrap(),
            format!("CREATE TABLE {T} (id pg_catalog.int4, q pg_catalog.int4, CHECK (q > 0))")
        );
        assert!(alter_stored_table(&stored, "ALTER TABLE t DROP COLUMN z").is_err());
    }

    #[test]
    fn other_alter_table_commands_are_refused() {
        let stored = format!("CREATE TABLE {T} (id int)");
        let error =
            alter_stored_table(&stored, "ALTER TABLE t ALTER COLUMN id SET NOT NULL").unwrap_err();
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
    fn rename_table_changes_the_table_its_foreign_keys_and_its_column_references() {
        let to = "__turso_ns2200_u";
        let own = format!("CREATE TABLE {T} (a int CHECK (t.a > 0), t int, CHECK (a < t.t))");
        assert_eq!(
            rename_table_in_stored_table(&own, T, to).unwrap(),
            Some(format!(
                "CREATE TABLE {to} (a pg_catalog.int4 CHECK (u.a > 0), t pg_catalog.int4, CHECK (a < u.t))"
            ))
        );
        let child = format!(
            "CREATE TABLE __turso_ns2200_c (t int REFERENCES {T} (a), \
             FOREIGN KEY (t) REFERENCES {T} (a))"
        );
        assert_eq!(
            rename_table_in_stored_table(&child, T, to).unwrap(),
            Some(format!(
                "CREATE TABLE __turso_ns2200_c (t pg_catalog.int4 REFERENCES {to} (a), \
                 FOREIGN KEY (t) REFERENCES {to} (a))"
            ))
        );
        let other = "CREATE TABLE __turso_ns2200_o (t int CHECK (t > 0))";
        assert_eq!(rename_table_in_stored_table(other, T, to).unwrap(), None);
    }

    #[test]
    fn rename_column_changes_each_place_that_names_the_column() {
        let own = format!(
            "CREATE TABLE {T} (a int CHECK (a > 0), b text DEFAULT 'a', \
             c int GENERATED ALWAYS AS (a * 2) STORED, a_type a, \
             PRIMARY KEY (a, b), CHECK (lower(b) <> 'a' AND t.a IS NOT NULL), \
             FOREIGN KEY (a) REFERENCES __turso_ns2200_p (a))"
        );
        assert_eq!(
            rename_column_in_stored_table(&own, T, "a", "n").unwrap(),
            Some(format!(
                "CREATE TABLE {T} (n pg_catalog.int4 CHECK (n > 0), b text DEFAULT 'a', \
                 c pg_catalog.int4 GENERATED ALWAYS AS (n * 2) STORED, a_type a, \
                 PRIMARY KEY (n, b), CHECK (lower(b) <> 'a' AND t.n IS NOT NULL), \
                 FOREIGN KEY (n) REFERENCES __turso_ns2200_p (a))"
            ))
        );
        let child = format!(
            "CREATE TABLE __turso_ns2200_c (a int REFERENCES {T} (a), b int, \
             FOREIGN KEY (b) REFERENCES {T} (a))"
        );
        assert_eq!(
            rename_column_in_stored_table(&child, T, "a", "n").unwrap(),
            Some(format!(
                "CREATE TABLE __turso_ns2200_c (a pg_catalog.int4 REFERENCES {T} (n), b pg_catalog.int4, \
                 FOREIGN KEY (b) REFERENCES {T} (n))"
            ))
        );
        let other = "CREATE TABLE __turso_ns2200_o (a int CHECK (a > 0))";
        assert_eq!(
            rename_column_in_stored_table(other, T, "a", "n").unwrap(),
            None
        );
    }

    /// pg-deparse quotes a new name that is a keyword. The keyword USER in the text stays a
    /// keyword.
    #[test]
    fn rename_column_to_the_spelling_of_a_keyword_quotes_the_name() {
        let stored = format!("CREATE TABLE {T} (c text DEFAULT user, CHECK (c <> user))");
        assert_eq!(
            rename_column_in_stored_table(&stored, T, "c", "user").unwrap(),
            Some(format!(
                "CREATE TABLE {T} (\"user\" text DEFAULT USER, CHECK (\"user\" <> USER))"
            ))
        );
    }

    #[test]
    fn rename_refuses_an_expression_that_it_cannot_walk() {
        let stored = format!("CREATE TABLE {T} (a xml, CHECK (xmlelement(name x, a) IS NOT NULL))");
        let error = rename_column_in_stored_table(&stored, T, "a", "n").unwrap_err();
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

    /// Each unqualified call: its name, its argument count and the statement text from its offset.
    fn calls(statement: &str) -> Vec<(String, usize, &str)> {
        unqualified_calls_of_table_statement(statement)
            .unwrap()
            .into_iter()
            .map(|call| (call.name, call.args, &statement[call.location..]))
            .collect()
    }

    #[test]
    fn unqualified_calls_are_the_calls_of_the_stored_expressions_with_their_places() {
        assert_eq!(
            calls(
                "CREATE TABLE t (a int DEFAULT f(g(1), 2), b int CHECK (public.h(b) > \"F\" ( )), \
                 c int GENERATED ALWAYS AS (f(a)) STORED, CHECK (count(*) > 0), \
                 d text DEFAULT substring('x' from 1))"
            ),
            [
                (
                    "f".to_string(),
                    2,
                    "f(g(1), 2), b int CHECK (public.h(b) > \"F\" ( )), \
                 c int GENERATED ALWAYS AS (f(a)) STORED, CHECK (count(*) > 0), \
                 d text DEFAULT substring('x' from 1))"
                ),
                (
                    "g".to_string(),
                    1,
                    "g(1), 2), b int CHECK (public.h(b) > \"F\" ( )), \
                 c int GENERATED ALWAYS AS (f(a)) STORED, CHECK (count(*) > 0), \
                 d text DEFAULT substring('x' from 1))"
                ),
                (
                    "F".to_string(),
                    0,
                    "\"F\" ( )), \
                 c int GENERATED ALWAYS AS (f(a)) STORED, CHECK (count(*) > 0), \
                 d text DEFAULT substring('x' from 1))"
                ),
                (
                    "f".to_string(),
                    1,
                    "f(a)) STORED, CHECK (count(*) > 0), \
                 d text DEFAULT substring('x' from 1))"
                ),
                (
                    "count".to_string(),
                    0,
                    "count(*) > 0), \
                 d text DEFAULT substring('x' from 1))"
                ),
            ]
        );
        assert_eq!(
            calls("ALTER TABLE t ADD COLUMN v int DEFAULT k() CHECK (pos(v))"),
            [
                ("k".to_string(), 0, "k() CHECK (pos(v))"),
                ("pos".to_string(), 1, "pos(v))"),
            ]
        );
        assert_eq!(
            calls("ALTER TABLE t ADD CONSTRAINT c CHECK (pos(v))"),
            [("pos".to_string(), 1, "pos(v))")]
        );
        assert_eq!(calls("ALTER TABLE t DROP COLUMN v"), []);
        assert_eq!(
            calls("CREATE POLICY p ON t USING (a = (SELECT f(1))) WITH CHECK (s.g(a) AND h())"),
            [
                ("f".to_string(), 1, "f(1))) WITH CHECK (s.g(a) AND h())"),
                ("h".to_string(), 0, "h())"),
            ]
        );
    }

    #[test]
    fn unqualified_calls_refuse_an_expression_with_a_part_that_the_walk_does_not_read() {
        for statement in [
            "CREATE TABLE t (a int CHECK (a > (SELECT f(1))))",
            "CREATE TABLE t (a int CHECK (sum(a) OVER (PARTITION BY f(a)) > 0))",
            "CREATE TABLE t (a xml CHECK (xmlelement(name x, f(a)) IS NOT NULL))",
            "CREATE POLICY p ON t USING (a = (SELECT f(b) FROM u))",
            "CREATE POLICY p ON t USING (a = (WITH w AS (SELECT f(1)) SELECT 1))",
        ] {
            let error = unqualified_calls_of_table_statement(statement).unwrap_err();
            assert!(
                matches!(
                    error,
                    ParseError::Sqlstate {
                        sqlstate: crate::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
                        ..
                    }
                ),
                "{statement}: {error:?}"
            );
        }
    }

    #[test]
    fn a_name_longer_than_an_identifier_of_postgresql_stays_whole() {
        let long = format!("__turso_ns2200_{}", "x".repeat(63));
        let stored = format!("CREATE TABLE {long} (a int)");
        assert_eq!(
            alter_stored_table(&stored, "ALTER TABLE t ADD COLUMN b int").unwrap(),
            format!("CREATE TABLE {long} (a pg_catalog.int4, b pg_catalog.int4)")
        );
    }

    /// A core name longer than the 63 bytes that the parse keeps of an identifier.
    fn long_name(name: &str) -> String {
        format!("__turso_ns2200_{name}_{}", "x".repeat(60))
    }

    #[test]
    fn a_long_engine_name_of_the_table_is_printed_whole() {
        let (table, renamed) = (long_name("t"), long_name("u"));
        // A UNIQUE constraint on the key makes the stored text a printed tree.
        let stored =
            crate::name_create_table("CREATE TABLE t (a text PRIMARY KEY UNIQUE)", &table).unwrap();
        assert_eq!(stored, format!("CREATE TABLE {table} (a text PRIMARY KEY)"));
        assert_eq!(
            rename_table_in_stored_table(&stored, &table, &renamed).unwrap(),
            Some(format!("CREATE TABLE {renamed} (a text PRIMARY KEY)"))
        );
    }

    #[test]
    fn a_long_engine_name_in_a_foreign_key_is_printed_whole() {
        // The two names differ only after the 63 bytes that the parse keeps.
        let parent = long_name("p");
        let child = format!("{parent}_c");
        let stored = format!("CREATE TABLE {child} (a int8 REFERENCES {parent} (b), c text)");
        let stored = alter_stored_table(
            &stored,
            &format!(
                "ALTER TABLE {child} ADD CONSTRAINT f FOREIGN KEY (c) REFERENCES {parent} (b)"
            ),
        )
        .unwrap();
        assert_eq!(
            stored,
            format!(
                "CREATE TABLE {child} (a int8 REFERENCES {parent} (b), c text, \
                 CONSTRAINT f FOREIGN KEY (c) REFERENCES {parent} (b))"
            )
        );
        assert_eq!(
            rename_column_in_stored_table(&stored, &parent, "b", "n").unwrap(),
            Some(format!(
                "CREATE TABLE {child} (a int8 REFERENCES {parent} (n), c text, \
                 CONSTRAINT f FOREIGN KEY (c) REFERENCES {parent} (n))"
            ))
        );
    }

    /// The placeholder of a long name in the printed text is not a name of the text.
    #[test]
    fn a_long_engine_name_is_printed_whole_next_to_a_name_like_its_placeholder() {
        let table = long_name("t");
        let stored = format!("CREATE TABLE {table} (turso_long_name_0_0 text)");
        assert_eq!(
            alter_stored_table(&stored, "ALTER TABLE t ADD COLUMN turso_long_name_1_ text")
                .unwrap(),
            format!("CREATE TABLE {table} (turso_long_name_0_0 text, turso_long_name_1_ text)")
        );
    }
}
