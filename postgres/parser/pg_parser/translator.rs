// PostgreSQL AST to Turso AST translator
//
// This module translates pg_query's PostgreSQL AST into Turso's SQL AST
// representation, handling the semantic differences between PostgreSQL and SQLite.

use crate::errcodes::{
    ERRCODE_DUPLICATE_ALIAS, ERRCODE_DUPLICATE_COLUMN, ERRCODE_DUPLICATE_OBJECT,
    ERRCODE_FEATURE_NOT_SUPPORTED, ERRCODE_INVALID_COLUMN_REFERENCE,
    ERRCODE_INVALID_GRANT_OPERATION, ERRCODE_INVALID_OBJECT_DEFINITION,
    ERRCODE_INVALID_PARAMETER_VALUE, ERRCODE_INVALID_SCHEMA_DEFINITION,
    ERRCODE_INVALID_TABLE_DEFINITION, ERRCODE_RESERVED_NAME, ERRCODE_SYNTAX_ERROR,
    ERRCODE_UNDEFINED_COLUMN, ERRCODE_UNDEFINED_OBJECT, ERRCODE_UNDEFINED_PARAMETER,
    ERRCODE_UNDEFINED_TABLE, ERRCODE_WINDOWING_ERROR,
};
use crate::names::{extract_key_columns, is_pg_catalog, schema_qualifier, strip_mangled_prefix};
use crate::policy_condition::written_condition;
use crate::ParseError;
use crate::ParseResult;
use pg_ast::view::a_const::Val;
use pg_ast::view::{ListRef, NodeRef, View};
use pg_ast::JoinType as PgJoinType;
use pg_ast::{
    AArrayExpr, AConst, AExpr, AIndirection, Alias, AlterSeqStmt, AlterTableCmd, AlterTableStmt,
    BoolExpr, BooleanTest, CaseExpr, CoalesceExpr, CollateClause, ColumnDef, ColumnRef,
    CommonTableExpr, Constraint, CreateFunctionStmt, CreatePolicyStmt, CreateRoleStmt,
    CreateSeqStmt, CreateStmt, CreateTableAsStmt, DefElem, DeleteStmt, DropStmt, ExplainStmt,
    FuncCall, FunctionParameter, GrantRoleStmt, IndexElem, IndexStmt, InsertStmt, IntoClause,
    JoinExpr, LockStmt, MinMaxExpr, NullTest, ObjectWithArgs, OnConflictClause, ParamRef,
    RangeFunction, RangeSubselect, RangeVar, RenameStmt, ReturningClause, RowExpr, SelectStmt,
    SqlValueFunction, SubLink, TransactionStmt, TruncateStmt, TypeCast, TypeName, UpdateStmt,
    WindowDef, WithClause,
};
use turso_ast as ast;
use turso_ast::GroupBy;

// This file is included with `#[path]`, so its own modules are found from
// pg_parser/, as from a mod.rs.
#[path = "translator/type_names.rs"]
mod type_names;

/// Result of translating a PostgreSQL command, which may include
/// prerequisite statements (e.g., implicit CREATE SEQUENCE for serial columns).
#[derive(Debug)]
pub struct TranslateResult {
    /// Prerequisite statements that must be executed before the main command.
    /// For example, serial columns generate implicit CREATE SEQUENCE statements.
    pub prereqs: Vec<ast::Stmt>,
    /// The main translated command.
    pub cmd: ast::Cmd,
    /// Statements that run after the main command, as `ALTER SEQUENCE ...
    /// OWNED BY` does for a serial column's sequence, which belongs to the
    /// table once the table exists.
    pub postreqs: Vec<ast::Stmt>,
    /// The sequences of the serial columns of a CREATE TABLE statement.
    pub serial_sequences: Vec<SerialSequence>,
    /// The names that the translation chose for the constraints that CREATE
    /// TABLE or ALTER TABLE ADD CONSTRAINT adds without a name, in the order
    /// of the text. Each `usize` is the byte offset in the statement text
    /// where the constraint starts. A name depends on the other constraints
    /// of the schema, and the schema can change before the text is
    /// translated again: when the connection prepares the statement again,
    /// or when the schema loads the stored text of the table. So the text
    /// must name the constraints.
    pub chosen_constraint_names: Vec<(usize, String)>,
}

/// The sequence of a serial column of a CREATE TABLE statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialSequence {
    pub column: String,
    /// The schema the sequence is in: the table's.
    pub schema: String,
    /// The sequence's bare name.
    pub name: String,
    options: SequenceOptions,
}

/// Whether a schema, by name, has a relation of a name.
type RelationNameCheck = Box<dyn Fn(&str, &str) -> bool>;

/// A function that returns what the schema of a table uses a name for. Its
/// arguments are the name of the schema if the statement gives one, the name of
/// the table, and the name to check.
type ConstraintNameCheck = Box<dyn Fn(Option<&str>, &str, &str) -> NameUse>;

/// What the schema of a table already uses a name for. CREATE TABLE and ALTER
/// TABLE ADD CONSTRAINT use this to choose the name of a new constraint. ALTER
/// TABLE ADD CONSTRAINT also uses it to refuse the name that the statement
/// gives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NameUse {
    /// A table, index, view or sequence of the schema has the name.
    pub relation: bool,
    /// A constraint of a table of the schema has the name.
    pub constraint: bool,
    /// A constraint of the table itself has the name.
    pub constraint_of_table: bool,
}

/// Translates a PostgreSQL query into Turso's AST
#[derive(Default)]
pub struct PostgreSQLTranslator {
    /// `TranslateResult::chosen_constraint_names` of the translation.
    chosen_constraint_names: std::cell::RefCell<Vec<(usize, String)>>,
    /// None when nothing is known about the schema, as in tests.
    relation_name_is_taken: Option<RelationNameCheck>,
    /// Generated columns already present in the table, used for ADD COLUMN validation.
    existing_generated_columns: Vec<String>,
    /// None when nothing is known about the schema, as in tests.
    constraint_name_use: Option<ConstraintNameCheck>,
    /// True when CREATE TABLE drops a UNIQUE constraint that repeats the PRIMARY KEY columns.
    merges_unique_with_primary_key: bool,
    /// The types that PREPARE declares for `$1`, `$2` and so on.
    parameter_types: Vec<ast::Type>,
    /// Whether a table that is written without a schema is a table of pg_catalog.
    tables_are_catalogs: bool,
}

impl PostgreSQLTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    /// For the body of a built-in SQL function, which names a table of pg_catalog without the
    /// schema and each other table with it.
    pub fn for_built_in_function() -> Self {
        Self {
            tables_are_catalogs: true,
            ..Self::default()
        }
    }

    /// Sets the types that PREPARE declares for `$1`, `$2` and so on. Later ones have no type.
    pub fn with_parameter_types(mut self, types: Vec<ast::Type>) -> Self {
        self.parameter_types = types;
        self
    }

    /// A translator that names a serial column's sequence around the
    /// relations its schema has, asking `is_taken(schema, name)`.
    pub fn with_relation_name_check(
        mut self,
        is_taken: impl Fn(&str, &str) -> bool + 'static,
    ) -> Self {
        self.relation_name_is_taken = Some(Box::new(is_taken));
        self
    }

    /// Translate an `ALTER TABLE ... ADD COLUMN` or `ADD CONSTRAINT` of a
    /// table with these generated columns.
    pub fn with_existing_generated_columns(mut self, columns: Vec<String>) -> Self {
        self.existing_generated_columns = columns;
        self
    }

    /// A translator that chooses and checks the name of a constraint that ALTER
    /// TABLE ADD CONSTRAINT adds. `name_use(schema, table, name)` tells it what
    /// the schema of the table uses `name` for.
    pub fn with_constraint_name_check(
        mut self,
        name_use: impl Fn(Option<&str>, &str, &str) -> NameUse + 'static,
    ) -> Self {
        self.constraint_name_use = Some(Box::new(name_use));
        self
    }

    /// Drops each UNIQUE constraint that repeats the PRIMARY KEY, as PostgreSQL does.
    /// Example: `CREATE TABLE t (a int PRIMARY KEY UNIQUE)` creates one index.
    /// Only for statements: in stored text, such a constraint came from ALTER TABLE and must stay.
    pub fn with_unique_merged_into_primary_key(mut self) -> Self {
        self.merges_unique_with_primary_key = true;
        self
    }

    /// Build a `QualifiedName` from a PG `RangeVar`, preserving schema qualifier.
    fn qualified_name_from_range_var(
        &self,
        range_var: View<'_, RangeVar>,
    ) -> Result<ast::QualifiedName, ParseError> {
        if !range_var.catalogname().unwrap_or_default().is_empty() {
            return Err(ParseError::not_supported("a cross-database reference"));
        }
        let is_information_schema_view = range_var.schemaname() == Some("information_schema")
            && is_information_schema_view(range_var.relname().unwrap_or_default());
        let mapped_name = if is_information_schema_view {
            format!(
                "pg_information_schema_{}",
                range_var.relname().unwrap_or_default()
            )
        } else {
            range_var.relname().unwrap_or_default().to_string()
        };
        let name = exact_name(mapped_name);
        let alias = range_var
            .alias()
            .filter(|a| !a.aliasname().unwrap_or_default().is_empty())
            .map(|a| exact_name(a.aliasname().unwrap_or_default()));
        let schema = if range_var.schemaname().unwrap_or_default().is_empty() {
            self.tables_are_catalogs.then_some("main")
        } else {
            Some(schema_qualifier(
                range_var.schemaname().unwrap_or_default(),
            )?)
        };
        let mut qn = match schema {
            Some(schema) => ast::QualifiedName::fullname(exact_name(schema), name),
            None => ast::QualifiedName::single(name),
        };
        qn.alias = alias;
        Ok(qn)
    }

    /// Translate a PostgreSQL parse result into Turso's format.
    /// For statements that may generate prerequisites (e.g., serial columns),
    /// use `translate_with_prereqs` instead.
    pub fn translate(&self, parse_result: &ParseResult) -> Result<ast::Stmt, ParseError> {
        let translated = self.translate_with_prereqs(parse_result)?;
        let ast::Cmd::Stmt(stmt) = translated.cmd else {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "expected a PostgreSQL statement".to_string(),
            ));
        };
        Ok(stmt)
    }

    /// Translate a PostgreSQL parse result, returning both the main command
    /// and any prerequisite statements (e.g., implicit CREATE SEQUENCE for serial columns).
    pub fn translate_with_prereqs(
        &self,
        parse_result: &ParseResult,
    ) -> Result<TranslateResult, ParseError> {
        let Some(node) = crate::first_statement(parse_result) else {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "No statements found".to_string(),
            ));
        };
        // CREATE TABLE is special: serial columns generate prerequisite CREATE SEQUENCE stmts
        if let NodeRef::CreateStmt(create) = node {
            return self.translate_create_table_with_prereqs(create);
        }

        let cmd = match node {
            NodeRef::ExplainStmt(explain) => self.translate_explain(explain)?,
            node => ast::Cmd::Stmt(self.translate_node(node)?),
        };

        Ok(TranslateResult {
            prereqs: vec![],
            cmd,
            postreqs: vec![],
            serial_sequences: vec![],
            chosen_constraint_names: self.chosen_constraint_names.take(),
        })
    }

    /// Translates EXPLAIN to core's `EXPLAIN QUERY PLAN`. The statement is typed as when it runs.
    // FIXME(pg-explain): prints core's plan (id, parent, notused, detail), not PostgreSQL's
    // "QUERY PLAN" tree. A printer of PostgreSQL's plan tree replaces this.
    fn translate_explain(&self, explain: View<'_, ExplainStmt>) -> Result<ast::Cmd, ParseError> {
        if !explain.options().is_empty() {
            return Err(ParseError::not_supported("EXPLAIN with options"));
        }
        let query = explain.query().expect("pg_query gives EXPLAIN a statement");
        Ok(ast::Cmd::ExplainQueryPlan {
            stmt: self.translate_node(query)?,
            format: ast::EqpFormat::Text,
        })
    }

    fn translate_node(&self, node: NodeRef<'_>) -> Result<ast::Stmt, ParseError> {
        Ok(match node {
            NodeRef::SelectStmt(select) => {
                // Top-level SELECT ... INTO is PG's legacy spelling of
                // CREATE TABLE AS.
                if select.into_clause().is_some() {
                    self.translate_select_into(select)?
                } else {
                    let select_ast = self.translate_select(select)?;
                    ast::Stmt::Select(select_ast)
                }
            }
            NodeRef::InsertStmt(insert) => self.translate_insert(insert)?,
            NodeRef::UpdateStmt(update) => self.translate_update(update)?,
            NodeRef::DeleteStmt(delete) => self.translate_delete(delete)?,
            NodeRef::TransactionStmt(txn) => self.translate_transaction(txn)?,
            NodeRef::LockStmt(lock) => self.translate_lock(lock)?,
            NodeRef::DropStmt(drop) => self.translate_drop(drop)?,
            NodeRef::AlterTableStmt(alter) => self.translate_alter_table(alter)?,
            NodeRef::RenameStmt(rename) => self.translate_rename_stmt(rename)?,
            NodeRef::IndexStmt(idx) => self.translate_create_index(idx)?,
            NodeRef::TruncateStmt(truncate) => self.translate_truncate(truncate)?,
            NodeRef::ViewStmt(_) => self.translate_create_view()?,
            NodeRef::CreateTableAsStmt(ctas) => self.translate_create_table_as(ctas)?,
            NodeRef::CreateEnumStmt(_) => {
                return Err(ParseError::internal_error(
                    "the frontend runs CREATE TYPE ... AS ENUM itself",
                ))
            }
            NodeRef::AlterEnumStmt(_) => {
                return Err(ParseError::internal_error(
                    "the frontend runs ALTER TYPE ... VALUE itself",
                ))
            }
            NodeRef::CreateDomainStmt(_) => {
                return Err(ParseError::internal_error(
                    "the frontend runs CREATE DOMAIN itself",
                ))
            }
            NodeRef::CreateRoleStmt(role) => translate_create_role(role)?,
            NodeRef::CreatePolicyStmt(policy) => self.translate_create_policy(policy)?,
            NodeRef::GrantRoleStmt(grant) => translate_grant_role(grant)?,
            NodeRef::DropRoleStmt(drop) => ast::Stmt::DropRole {
                if_exists: drop.missing_ok(),
                roles: role_list(drop.roles(), "DROP ROLE")?,
            },
            NodeRef::CopyStmt(_) => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "COPY is handled at the postgres frontend layer".to_string(),
                ))
            }
            NodeRef::CreateSeqStmt(seq) => self.translate_create_sequence(seq)?,
            NodeRef::AlterSeqStmt(alter) => self.translate_alter_sequence(alter)?,
            // FIXME(pg-triggers): tursopg cannot run PL/pgSQL or C trigger functions, so it refuses
            // every trigger. Calling trigger functions from pg_trigger replaces this.
            NodeRef::CreateTrigStmt(_) => {
                return Err(ParseError::not_supported("CREATE TRIGGER"));
            }
            _ => {
                let error = ParseError::not_supported(node_ref_name(&node));
                return Err(match unsupported_statement_hint(&node) {
                    Some(hint) => error.with_hint(hint),
                    None => error,
                });
            }
        })
    }

    fn translate_lock(&self, lock: View<'_, LockStmt>) -> Result<ast::Stmt, ParseError> {
        if lock.mode() != 1 || lock.nowait() {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "only LOCK IN ACCESS SHARE MODE without NOWAIT is supported".to_string(),
            ));
        }
        // FIXME(pg-lock): core has no table locks. LOCK only checks that each table exists
        // and that the role has a privilege on it. Real table locks replace this.
        let mut tables = lock
            .relations()
            .iter()
            .map(|relation| match relation {
                Some(NodeRef::RangeVar(range_var)) => self.translate_range_var(range_var),
                _ => Err(ParseError::internal_error(
                    "LOCK names a table that is not a RangeVar".to_string(),
                )),
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter();
        let first = tables
            .next()
            .ok_or_else(|| ParseError::internal_error("LOCK names no table".to_string()))?;
        Ok(ast::Stmt::Select(ast::Select {
            with: None,
            body: ast::SelectBody {
                select: ast::OneSelect::Select {
                    distinctness: None,
                    columns: vec![ast::ResultColumn::Expr(
                        Box::new(ast::Expr::Literal(ast::Literal::Numeric("0".into()))),
                        // Typed statements need column names. PostgreSQL names this one `?column?`.
                        Some(ast::As::ImplicitColumnName(exact_name("?column?"))),
                    )],
                    from: Some(ast::FromClause {
                        select: Box::new(first),
                        joins: tables
                            .map(|table| ast::JoinedSelectTable {
                                operator: ast::JoinOperator::Comma,
                                table: Box::new(table),
                                constraint: None,
                            })
                            .collect(),
                    }),
                    where_clause: None,
                    group_by: None,
                    window_clause: vec![],
                },
                compounds: vec![],
            },
            order_by: vec![],
            limit: Some(ast::Limit {
                expr: Box::new(ast::Expr::Literal(ast::Literal::Numeric("0".into()))),
                offset: None,
            }),
        }))
    }

    /// Translate a PostgreSQL CREATE TABLE statement into Turso AST.
    /// The table is not STRICT. STRICT tables are a SQLite feature.
    fn translate_create_table(
        &self,
        create: View<'_, CreateStmt>,
    ) -> Result<(ast::Stmt, Vec<SerialSequence>), ParseError> {
        use pg_ast::ConstrType;

        let relation = create
            .relation()
            .ok_or_else(|| ParseError::internal_error("CREATE TABLE missing table name"))?;

        let tbl_name = self.qualified_name_from_range_var(relation)?;

        reject_temporary(relation, "CREATE TEMPORARY TABLE")?;
        if create.partbound().is_some() || create.partspec().is_some() {
            return Err(ParseError::not_supported("table partitioning"));
        }
        if !create.inh_relations().is_empty() {
            return Err(ParseError::not_supported("CREATE TABLE ... INHERITS"));
        }
        if create.of_typename().is_some() {
            return Err(ParseError::not_supported("CREATE TABLE ... OF type"));
        }
        reject_table_storage_clauses(
            create.options(),
            create.tablespacename().unwrap_or_default(),
            create.access_method().unwrap_or_default(),
        )?;
        if matches!(
            create.oncommit(),
            pg_ast::OnCommitAction::OncommitDeleteRows | pg_ast::OnCommitAction::OncommitDrop
        ) {
            return Err(ParseError::not_supported("ON COMMIT DELETE ROWS / DROP"));
        }

        if create.table_elts().is_empty() {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "CREATE TABLE with no columns is not yet supported",
            ));
        }

        let mut columns = Vec::new();
        let mut table_constraints = Vec::new();
        // Collect implicit sequence names for serial columns
        let mut serial_sequences: Vec<SerialSequence> = Vec::new();

        let mut names = ConstraintNames::default();
        for elt in create.table_elts() {
            match elt {
                Some(NodeRef::Constraint(c)) => {
                    if !c.conname().unwrap_or_default().is_empty() {
                        names
                            .used
                            .insert(c.conname().unwrap_or_default().to_string());
                    }
                }
                Some(NodeRef::ColumnDef(col)) => {
                    for constraint in col.constraints().iter().flatten() {
                        if let NodeRef::Constraint(c) = constraint {
                            if c.conname().unwrap_or_default().is_empty() {
                                continue;
                            }
                            if c.contype() == ConstrType::ConstrNotnull {
                                names
                                    .not_null
                                    .insert(c.conname().unwrap_or_default().to_string());
                            } else {
                                names
                                    .used
                                    .insert(c.conname().unwrap_or_default().to_string());
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // The columns of a table-level PK. PostgreSQL refuses a second PRIMARY KEY,
        // also when one is a column constraint.
        let is_primary = |node: Option<NodeRef<'_>>| {
            matches!(node, Some(NodeRef::Constraint(c))
                if c.contype() == ConstrType::ConstrPrimary)
        };
        let mut table_pk_columns = Vec::new();
        let mut primary_keys = 0;
        for elt in create.table_elts() {
            match elt {
                Some(NodeRef::Constraint(constraint)) if is_primary(elt) => {
                    table_pk_columns = extract_key_columns(constraint.keys())?;
                    primary_keys += 1;
                }
                Some(NodeRef::ColumnDef(col)) => {
                    primary_keys += col.constraints().iter().filter(|c| is_primary(*c)).count();
                }
                _ => {}
            }
        }
        if primary_keys > 1 {
            return Err(ParseError::sqlstate(
                ERRCODE_INVALID_TABLE_DEFINITION,
                format!(
                    "multiple primary keys for table \"{}\" are not allowed",
                    tbl_name.name.as_str()
                ),
            ));
        }

        validate_generated_columns(
            create.table_elts(),
            relation,
            create.inh_relations().is_empty(),
            &[],
        )?;

        reject_restrict_reference_after_table_foreign_key_action(create.table_elts())?;
        // A repeated column name is refused before a system column name, as in
        // MergeAttributes (tablecmds.c) and CheckAttributeNamesTypes (heap.c).
        // FIXME(pg-catalog): PostgreSQL looks up the column types between the two checks, so
        // `ctid nosuchtype` gives 42704 there and 42701 here. A type lookup here replaces this.
        let column_names: Vec<&str> = (create.table_elts().iter())
            .filter_map(|elt| match elt {
                Some(NodeRef::ColumnDef(col_def)) => Some(col_def.colname().unwrap_or_default()),
                _ => None,
            })
            .collect();
        for (position, name) in column_names.iter().enumerate() {
            if column_names[..position].contains(name) {
                return Err(ParseError::sqlstate(
                    ERRCODE_DUPLICATE_COLUMN,
                    format!("column \"{name}\" specified more than once"),
                ));
            }
        }
        column_names
            .into_iter()
            .try_for_each(reject_system_column_name)?;
        for elt in create.table_elts() {
            let Some(ref inner) = elt else { continue };
            match inner {
                NodeRef::ColumnDef(col_def) => {
                    let (col, foreign_keys) = self.translate_create_table_column(
                        *col_def,
                        &table_pk_columns,
                        relation,
                        &tbl_name,
                        &mut serial_sequences,
                        &mut names,
                    )?;
                    columns.push(col);
                    // PostgreSQL applies the foreign keys of a table in the
                    // order in which it creates them, which is the order of
                    // the text. Turso, as SQLite, puts the keys of REFERENCES
                    // clauses before the FOREIGN KEY table constraints. As a
                    // table constraint, the key keeps its place in the text.
                    for fk in foreign_keys {
                        let columns = [col_def.colname().unwrap_or_default().to_string()];
                        table_constraints.push(self.pg_fk_to_table_constraint(&fk, &columns));
                    }
                }
                NodeRef::Constraint(constraint) => {
                    reject_constraint_attributes(*constraint)?;
                    let contype = constraint.contype();
                    match contype {
                        ConstrType::ConstrPrimary => {
                            let pk_cols = extract_key_columns(constraint.keys())?;
                            table_constraints.push(ast::NamedTableConstraint {
                                name: if constraint.conname().unwrap_or_default().is_empty() {
                                    None
                                } else {
                                    Some(exact_name(
                                        constraint.conname().unwrap_or_default().to_string(),
                                    ))
                                },
                                constraint: ast::TableConstraint::PrimaryKey {
                                    columns: pk_cols
                                        .into_iter()
                                        .map(|c| ast::SortedColumn {
                                            expr: Box::new(ast::Expr::Id(exact_name(c))),
                                            order: None,
                                            nulls: None,
                                        })
                                        .collect(),
                                    auto_increment: false,
                                    conflict_clause: None,
                                },
                            });
                        }
                        ConstrType::ConstrUnique => {
                            table_constraints.push(ast::NamedTableConstraint {
                                name: if constraint.conname().unwrap_or_default().is_empty() {
                                    None
                                } else {
                                    Some(exact_name(
                                        constraint.conname().unwrap_or_default().to_string(),
                                    ))
                                },
                                constraint: Self::unique_constraint(&extract_key_columns(
                                    constraint.keys(),
                                )?),
                            });
                        }
                        ConstrType::ConstrForeign => {
                            let mut fk = extract_foreign_key(*constraint)?;
                            let columns = extract_key_columns(constraint.fk_attrs())?;
                            fk.name = Some(self.new_table_constraint_name(
                                relation,
                                *constraint,
                                Some(columns.join("_")),
                                "fkey",
                                &mut names.used,
                                &names.not_null,
                            ));
                            table_constraints.push(self.pg_fk_to_table_constraint(&fk, &columns));
                        }
                        ConstrType::ConstrCheck => {
                            if let Some(ref raw_expr) = constraint.raw_expr() {
                                let expr = self.translate_expr(*raw_expr)?;
                                table_constraints.push(ast::NamedTableConstraint {
                                    name: Some(exact_name(self.new_check_name(
                                        relation,
                                        *constraint,
                                        &mut names,
                                    ))),
                                    constraint: ast::TableConstraint::Check {
                                        expr: Box::new(expr),
                                        source: None,
                                    },
                                });
                            }
                        }
                        other => {
                            return Err(ParseError::not_supported(format!(
                                "table constraint {}",
                                constr_type_name(other)
                            )))
                        }
                    }
                }
                NodeRef::TableLikeClause(_) => {
                    return Err(ParseError::not_supported("CREATE TABLE ... (LIKE ...)"))
                }
                other => {
                    return Err(ParseError::not_supported(format!(
                        "CREATE TABLE element {}",
                        node_ref_name(other)
                    )))
                }
            }
        }

        let stmt = ast::Stmt::CreateTable {
            temporary: false,
            if_not_exists: create.if_not_exists(),
            tbl_name,
            body: ast::CreateTableBody::ColumnsAndConstraints {
                columns,
                constraints: table_constraints,
                options: ast::TableOptions {
                    without_rowid_text: None,
                    strict_text: None,
                },
            },
        };
        Ok((stmt, serial_sequences))
    }

    /// Translate CREATE TABLE, generating prerequisite CREATE SEQUENCE statements
    /// for any serial columns. The sequences go to the namespace of the table,
    /// which the column defaults name too, so they stay bound to the table
    /// whatever `search_path` is later.
    fn translate_create_table_with_prereqs(
        &self,
        create: View<'_, CreateStmt>,
    ) -> Result<TranslateResult, ParseError> {
        // The constraint is removed in a copy of the arena: the parse may only be read.
        let merged;
        let create = if self.merges_unique_with_primary_key {
            let mut tree = create.ast().clone();
            crate::stored_table::merge_unique_with_primary_key(&mut tree, create.id())?;
            merged = tree;
            built(&merged, create.id())?
        } else {
            create
        };
        let (stmt, serial_sequences) = self.translate_create_table(create)?;
        let ast::Stmt::CreateTable { tbl_name, .. } = &stmt else {
            unreachable!("translate_create_table returns a CREATE TABLE statement");
        };
        let namespace = serial_sequence_namespace(tbl_name);

        let prereqs = serial_sequences
            .iter()
            .map(|sequence| ast::Stmt::CreateSequence {
                if_not_exists: false,
                seq_name: ast::QualifiedName::fullname(
                    exact_name(&namespace),
                    exact_name(&sequence.name),
                ),
                start: sequence.options.start,
                increment: sequence.options.increment,
                min_value: sequence.options.min_value,
                max_value: sequence.options.max_value,
                cycle: sequence.options.cycle,
                data_type: Some(sequence.options.data_type.ast_type()),
            })
            .collect();
        // PostgreSQL links a serial column's sequence to the column once the
        // table exists, so the sequence belongs to the table.
        let postreqs = serial_sequences
            .iter()
            .map(|sequence| ast::Stmt::AlterSequenceOwnedBy {
                seq_name: ast::QualifiedName::fullname(
                    exact_name(&namespace),
                    exact_name(&sequence.name),
                ),
                owner: Some((tbl_name.clone(), exact_name(&sequence.column))),
            })
            .collect();

        Ok(TranslateResult {
            prereqs,
            cmd: ast::Cmd::Stmt(stmt),
            postreqs,
            serial_sequences,
            chosen_constraint_names: self.chosen_constraint_names.take(),
        })
    }

    /// Translates `ALTER SEQUENCE name OWNED BY { table.column | NONE }`, the
    /// one ALTER SEQUENCE form supported.
    fn translate_alter_sequence(
        &self,
        alter: View<'_, AlterSeqStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        let Some(sequence) = alter.sequence() else {
            return Err(ParseError::internal_error(
                "ALTER SEQUENCE: missing name".to_string(),
            ));
        };
        if alter.missing_ok() {
            return Err(ParseError::not_supported("ALTER SEQUENCE IF EXISTS"));
        }
        let seq_name = self.qualified_name_from_range_var(sequence)?;
        let mut owner = None;
        for option in alter.options() {
            let Some(NodeRef::DefElem(elem)) = option else {
                continue;
            };
            if elem.defname() != Some("owned_by") {
                let error = ParseError::not_supported(format!(
                    "ALTER SEQUENCE {}",
                    elem.defname()
                        .unwrap_or_default()
                        .to_uppercase()
                        .replace('_', " ")
                ));
                return Err(if elem.defname() == Some("restart") {
                    error.with_hint("Run SELECT setval('seq', n, false), where n is the value to restart at; the next nextval returns n.")
                } else {
                    error
                });
            }
            let Some(NodeRef::List(list)) = elem.arg() else {
                return Err(ParseError::internal_error(
                    "ALTER SEQUENCE OWNED BY: invalid owner".to_string(),
                ));
            };
            let names = extract_key_columns(list.items())?;
            owner = Some(match names.as_slice() {
                [none] if none.eq_ignore_ascii_case("none") => None,
                [table, column] => Some((
                    ast::QualifiedName::single(exact_name(table)),
                    exact_name(column),
                )),
                [schema, table, column] => Some((
                    ast::QualifiedName::fullname(exact_name(schema), exact_name(table)),
                    exact_name(column),
                )),
                [_] => {
                    return Err(ParseError::syntax_error("invalid OWNED BY option")
                        .with_hint("Specify OWNED BY table.column or OWNED BY NONE."))
                }
                _ => {
                    return Err(ParseError::not_supported(
                        "OWNED BY with four or more name parts",
                    ))
                }
            });
        }
        let Some(owner) = owner else {
            return Err(ParseError::not_supported("ALTER SEQUENCE without OWNED BY"));
        };
        Ok(ast::Stmt::AlterSequenceOwnedBy { seq_name, owner })
    }

    /// Translate a single PG column definition for CREATE TABLE to a Turso AST ColumnDefinition.
    /// Handles SERIAL/BIGSERIAL as NOT NULL + DEFAULT nextval(), column-level PK, and type mapping.
    /// Returns the foreign key of the column's REFERENCES clause apart from the definition.
    fn translate_create_table_column(
        &self,
        col_def: View<'_, ColumnDef>,
        table_pk_columns: &[String],
        relation: View<'_, RangeVar>,
        tbl_name: &ast::QualifiedName,
        serial_sequences: &mut Vec<SerialSequence>,
        names: &mut ConstraintNames,
    ) -> Result<(ast::ColumnDefinition, Vec<PgForeignKey>), ParseError> {
        use pg_ast::ConstrType;

        let name = col_def.colname().unwrap_or_default().to_string();
        let (col_type, serial_type) = self.translate_column_type(col_def)?;
        let is_serial = serial_type.is_some();

        // Serial does NOT imply PRIMARY KEY in PostgreSQL
        let mut is_primary_key = false;
        let mut pk_conname: Option<ast::Name> = None;
        let mut is_not_null = col_def.is_not_null() || is_serial;
        let mut not_null_conname: Option<&str> = None;
        let mut is_unique = false;
        let mut unique_conname: Option<ast::Name> = None;
        let mut default_expr: Option<ast::Expr> = None;
        let mut foreign_keys: Vec<PgForeignKey> = Vec::new();
        let mut check_constraints = Vec::new();
        let mut stored_generated_constraint: Option<ast::NamedColumnConstraint> = None;
        let mut identity = None;
        let mut has_identity = false;
        let mut explicit_default = false;
        let mut explicit_null = false;

        for constraint_node in col_def.constraints() {
            let Some(NodeRef::Constraint(constraint)) = constraint_node else {
                return Err(ParseError::internal_error(
                    "unexpected column constraint node",
                ));
            };
            reject_constraint_attributes(constraint)?;
            let contype = constraint.contype();
            match contype {
                ConstrType::ConstrPrimary => {
                    is_primary_key = true;
                    if !constraint.conname().unwrap_or_default().is_empty() {
                        pk_conname = Some(exact_name(
                            constraint.conname().unwrap_or_default().to_string(),
                        ));
                    }
                }
                ConstrType::ConstrNotnull => {
                    is_not_null = true;
                    record_not_null_name(&mut not_null_conname, constraint)?;
                }
                ConstrType::ConstrUnique => {
                    is_unique = true;
                    if !constraint.conname().unwrap_or_default().is_empty() {
                        unique_conname = Some(exact_name(
                            constraint.conname().unwrap_or_default().to_string(),
                        ));
                    }
                }
                ConstrType::ConstrDefault => {
                    let raw_expr = constraint
                        .raw_expr()
                        .ok_or_else(|| ParseError::internal_error("DEFAULT missing expression"))?;
                    if explicit_default {
                        return Err(ParseError::syntax_error(format!(
                            "multiple default values specified for column \"{name}\" of table \"{}\"",
                            tbl_name.name.as_str()
                        )));
                    }
                    explicit_default = true;
                    default_expr = Some(self.translate_expr(raw_expr)?);
                }
                ConstrType::ConstrCheck => {
                    if let Some(ref raw_expr) = constraint.raw_expr() {
                        check_constraints.push(ast::NamedColumnConstraint {
                            name: Some(exact_name(
                                self.new_check_name(relation, constraint, names),
                            )),
                            constraint: ast::ColumnConstraint::Check {
                                expr: Box::new(self.translate_expr(*raw_expr)?),
                                source: None,
                            },
                        });
                    }
                }
                ConstrType::ConstrForeign => {
                    let mut fk = extract_foreign_key(constraint)?;
                    fk.name = Some(self.new_table_constraint_name(
                        relation,
                        constraint,
                        Some(name.clone()),
                        "fkey",
                        &mut names.used,
                        &names.not_null,
                    ));
                    foreign_keys.push(fk);
                }
                ConstrType::ConstrGenerated => {
                    stored_generated_constraint =
                        Some(self.translate_generated_constraint(constraint)?);
                }
                ConstrType::ConstrIdentity => {
                    if has_identity {
                        return Err(ParseError::syntax_error(format!(
                            "multiple identity specifications for column \"{name}\" of table \"{}\"",
                            tbl_name.name.as_str()
                        )));
                    }
                    if is_serial {
                        return Err(ParseError::syntax_error(format!(
                            "both default and identity specified for column \"{name}\" of table \"{}\"",
                            tbl_name.name.as_str()
                        )));
                    }
                    let Some(identity_type) = SequenceDataType::of_type(&col_type) else {
                        return Err(ParseError::sqlstate(
                            ERRCODE_INVALID_PARAMETER_VALUE,
                            "identity column type must be smallint, integer, or bigint",
                        ));
                    };
                    has_identity = true;
                    let (sequence_name, option_nodes) =
                        identity_sequence_name(constraint.options(), tbl_name)?;
                    let options = SequenceOptions::new(option_nodes, Some(identity_type))?;
                    default_expr = Some(self.serial_default(
                        tbl_name,
                        &name,
                        sequence_name,
                        options,
                        serial_sequences,
                    )?);
                    is_not_null = true;
                    identity = Some(if constraint.generated_when() == b'a' {
                        ast::IdentityKind::Always
                    } else {
                        ast::IdentityKind::ByDefault
                    });
                }
                ConstrType::ConstrNull => explicit_null = true,
                ConstrType::ConstrAttrNotDeferrable | ConstrType::ConstrAttrImmediate => {}
                other => {
                    return Err(ParseError::not_supported(format!(
                        "column constraint {}",
                        constr_type_name(other)
                    )))
                }
            }
        }

        if has_identity && explicit_default {
            return Err(ParseError::syntax_error(format!(
                "both default and identity specified for column \"{name}\" of table \"{}\"",
                tbl_name.name.as_str()
            )));
        }
        // Serial and identity columns are NOT NULL, so an explicit NULL conflicts.
        if (has_identity || is_serial) && explicit_null {
            return Err(ParseError::syntax_error(format!(
                "conflicting NULL/NOT NULL declarations for column \"{name}\" of table \"{}\"",
                tbl_name.name.as_str()
            )));
        }

        // Build constraints list
        let mut constraints = Vec::new();
        constraints.extend(column_collation(col_def)?);

        // A serial column already gets a default, so a DEFAULT in the statement is a second one.
        if let Some(serial_type) = serial_type {
            if explicit_default {
                return Err(ParseError::syntax_error(format!(
                    "multiple default values specified for column \"{name}\" of table \"{}\"",
                    tbl_name.name.as_str()
                )));
            }
            default_expr = Some(self.serial_default(
                tbl_name,
                &name,
                None,
                SequenceOptions::new([], Some(serial_type))?,
                serial_sequences,
            )?);
        }

        // PRIMARY KEY. The table has no table-level key, because CREATE TABLE refuses two keys.
        if is_primary_key {
            constraints.push(ast::NamedColumnConstraint {
                name: pk_conname,
                constraint: ast::ColumnConstraint::PrimaryKey {
                    order: None,
                    conflict_clause: None,
                    auto_increment: false,
                },
            });
        }

        // PostgreSQL makes each PRIMARY KEY column NOT NULL. The PostgreSQL
        // catalog reads the name of the constraint from here.
        if is_not_null || is_primary_key || table_pk_columns.contains(&name) {
            constraints.push(ast::NamedColumnConstraint {
                name: not_null_conname.map(exact_name),
                constraint: ast::ColumnConstraint::NotNull {
                    nullable: false,
                    conflict_clause: None,
                },
            });
        }

        // UNIQUE
        if is_unique {
            constraints.push(ast::NamedColumnConstraint {
                name: unique_conname,
                constraint: ast::ColumnConstraint::Unique(None),
            });
        }

        // DEFAULT
        if let Some(expr) = default_expr {
            constraints.push(ast::NamedColumnConstraint {
                name: None,
                constraint: ast::ColumnConstraint::Default(Box::new(expr)),
            });
        }

        constraints.extend(check_constraints);

        if let Some(gen) = stored_generated_constraint {
            constraints.push(gen);
        }

        if let Some(kind) = identity {
            constraints.push(ast::NamedColumnConstraint {
                name: None,
                constraint: ast::ColumnConstraint::Identity(kind),
            });
        }

        Ok((
            ast::ColumnDefinition {
                col_name: exact_name(name),
                col_type: Some(col_type),
                constraints,
            },
            foreign_keys,
        ))
    }

    /// The column's type, and its sequence's integer type when the type is a serial name.
    /// Only an unqualified name is a serial name.
    fn translate_column_type(
        &self,
        col_def: View<'_, ColumnDef>,
    ) -> Result<(ast::Type, Option<SequenceDataType>), ParseError> {
        let type_name = col_def
            .type_name()
            .ok_or_else(|| ParseError::internal_error("column definition missing type"))?;
        if type_name.setof() {
            return Err(ParseError::sqlstate(
                ERRCODE_INVALID_TABLE_DEFINITION,
                format!(
                    "column \"{}\" cannot be declared SETOF",
                    col_def.colname().unwrap_or_default()
                ),
            ));
        }
        let names: Vec<_> = type_name.names().iter().collect();
        let serial_type = match names.as_slice() {
            [Some(NodeRef::String(name))] if !type_name.pct_type() => match name.sval() {
                "smallserial" | "serial2" => Some(SequenceDataType::Smallint),
                "serial" | "serial4" => Some(SequenceDataType::Integer),
                "bigserial" | "serial8" => Some(SequenceDataType::Bigint),
                _ => None,
            },
            _ => None,
        };
        let mut col_type = self.translate_type_name(type_name)?;
        // attndims keeps the number of array bounds, though the type ignores it.
        col_type.array_dimensions = u32::try_from(type_name.array_bounds().len())
            .ok()
            .filter(|dimensions| *dimensions <= ast::MAX_ARRAY_DIMENSIONS)
            // FIXME(pg-array-dims): PostgreSQL takes any number of array bounds. Core
            // keeps at most MAX_ARRAY_DIMENSIONS. A wider attndims removes this.
            .ok_or_else(|| {
                ParseError::not_supported(format!(
                    "a column type with more than {} array bounds",
                    ast::MAX_ARRAY_DIMENSIONS
                ))
            })?;
        if let Some(serial_type) = serial_type {
            if col_type.array_dimensions > 0 {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "array of serial is not implemented",
                ));
            }
            // A modifier such as `serial(3)` stays, so the integer type refuses it.
            col_type.name = serial_type.ast_type().name;
        }
        Ok((col_type, serial_type))
    }

    /// The name of the sequence of serial column `column` of table
    /// `tbl_name`: `<table>_<column>_seq`, unless a
    /// relation of the table's schema has that name; then it is the first
    /// of `<table>_<column>_seq1`, `<table>_<column>_seq2`, ... that none
    /// has, as PostgreSQL names it.
    fn serial_sequence_name(&self, tbl_name: &ast::QualifiedName, column: &str) -> String {
        let default_name = default_serial_sequence_name(tbl_name, column);
        let Some(is_taken) = &self.relation_name_is_taken else {
            return default_name;
        };
        let schema = serial_sequence_namespace(tbl_name);
        let Ok(name) = available_object_name(tbl_name.name.as_str(), Some(column), "seq", |name| {
            Ok::<_, std::convert::Infallible>(is_taken(&schema, name))
        });
        name
    }

    /// Record the sequence of a serial or identity column and return the
    /// `nextval` default that draws from it.
    fn serial_default(
        &self,
        tbl_name: &ast::QualifiedName,
        column: &str,
        explicit_name: Option<SequenceName>,
        options: SequenceOptions,
        serial_sequences: &mut Vec<SerialSequence>,
    ) -> Result<ast::Expr, ParseError> {
        let (schema, seq_name) = match explicit_name {
            Some(SequenceName { schema, name }) => (
                schema.unwrap_or_else(|| serial_sequence_namespace(tbl_name)),
                name,
            ),
            None => {
                // Stored text names the sequence's schema for each serial column, so a loaded
                // table (mangled name) always names its sequence.
                if bare_table_name(tbl_name.name.as_str()) != tbl_name.name.as_str() {
                    return Err(ParseError::internal_error(format!(
                        "the stored text of table \"{}\" does not name the sequence of column \"{column}\"",
                        tbl_name.name.as_str()
                    )));
                }
                (
                    serial_sequence_namespace(tbl_name),
                    self.serial_sequence_name(tbl_name, column),
                )
            }
        };
        let sequence = [schema.as_str(), seq_name.as_str()];
        serial_sequences.push(SerialSequence {
            column: column.to_string(),
            schema: schema.clone(),
            name: seq_name.clone(),
            options,
        });
        // Same form as PostgreSQL: `pg_catalog.nextval('schema.seq'::pg_catalog.regclass)`.
        Ok(function_call(
            &qualified_function_name("pg_catalog", "nextval"),
            vec![ast::Expr::Cast {
                expr: Box::new(ast::Expr::Literal(ast::Literal::String(format!(
                    "'{}'",
                    crate::sequence_name_text(&sequence).replace('\'', "''")
                )))),
                type_name: Some(ast::Type {
                    namespace: None,
                    name: "regclass".to_string(),
                    size: None,
                    array_dimensions: 0,
                }),
            }],
        ))
    }

    /// Translates `GENERATED ALWAYS AS (expr) STORED` of a column.
    fn translate_generated_constraint(
        &self,
        constraint: View<'_, Constraint>,
    ) -> Result<ast::NamedColumnConstraint, ParseError> {
        let raw_expr = constraint
            .raw_expr()
            .ok_or_else(|| ParseError::internal_error("GENERATED column missing expression"))?;
        // FIXME(pg-virtual-generated): PostgreSQL 18 makes generated columns VIRTUAL by default.
        // Core's virtual columns follow SQLite's rules, so only STORED is accepted.
        if constraint.generated_kind() == b'v' {
            return Err(ParseError::not_supported("a virtual generated column")
                .with_hint("Use GENERATED ALWAYS AS (...) STORED."));
        }
        Ok(ast::NamedColumnConstraint {
            name: None,
            constraint: ast::ColumnConstraint::Generated {
                generated_always: true,
                expr: Box::new(self.translate_expr(raw_expr)?),
                typ: Some(ast::GeneratedColumnType::Stored),
            },
        })
    }

    /// Convert a PgForeignKey to an AST ForeignKeyClause.
    fn pg_fk_to_fk_clause(&self, fk: &PgForeignKey) -> ast::ForeignKeyClause {
        let mut args = Vec::new();
        if let Some(ref action) = fk.on_delete {
            if let Some(act) = parse_ref_act(action) {
                args.push(ast::RefArg::OnDelete(act));
            }
        }
        if let Some(ref action) = fk.on_update {
            if let Some(act) = parse_ref_act(action) {
                args.push(ast::RefArg::OnUpdate(act));
            }
        }
        ast::ForeignKeyClause {
            tbl_name: exact_name(fk.ref_table.clone()),
            columns: fk
                .ref_columns
                .iter()
                .map(|c| ast::IndexedColumn {
                    col_name: exact_name(c.clone()),
                    collation_name: None,
                    order: None,
                })
                .collect(),
            args,
        }
    }

    /// Convert a PgForeignKey on the child columns `columns` to a table-level
    /// FOREIGN KEY constraint.
    fn pg_fk_to_table_constraint(
        &self,
        fk: &PgForeignKey,
        columns: &[String],
    ) -> ast::NamedTableConstraint {
        ast::NamedTableConstraint {
            name: fk.name.clone().map(exact_name),
            constraint: ast::TableConstraint::ForeignKey {
                columns: columns
                    .iter()
                    .map(|c| ast::IndexedColumn {
                        col_name: exact_name(c.clone()),
                        collation_name: None,
                        order: None,
                    })
                    .collect(),
                clause: self.pg_fk_to_fk_clause(fk),
                defer_clause: None,
            },
        }
    }

    fn translate_transaction(
        &self,
        txn: View<'_, TransactionStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        use pg_ast::TransactionStmtKind;

        // Implementing AND CHAIN requires more than translation: on an
        // aborted block PostgreSQL still starts the chained transaction, and
        // the frontend's aborted-state redirect (tx_gate in
        // postgres/frontend/statement.rs) ends the block without chaining.
        // The and_chain_is_rejected_in_every_transaction_state test pins the
        // rejection and says what must change.
        if txn.chain() {
            return Err(ParseError::not_supported("COMMIT/ROLLBACK AND CHAIN")
                .with_hint("Run COMMIT or ROLLBACK, then BEGIN with the same isolation level."));
        }
        check_transaction_options(txn.options(), true)?;

        match txn.kind() {
            TransactionStmtKind::TransStmtBegin | TransactionStmtKind::TransStmtStart => {
                let access_mode = last_access_mode_option(txn.options()).map(|ro| {
                    if ro {
                        ast::AccessMode::ReadOnly
                    } else {
                        ast::AccessMode::ReadWrite
                    }
                });
                Ok(ast::Stmt::Begin {
                    typ: Some(ast::TransactionType::Concurrent),
                    name: None,
                    access_mode,
                })
            }
            TransactionStmtKind::TransStmtCommit => Ok(ast::Stmt::Commit { name: None }),
            TransactionStmtKind::TransStmtRollback => Ok(ast::Stmt::Rollback {
                tx_name: None,
                savepoint_name: None,
            }),
            TransactionStmtKind::TransStmtSavepoint => Ok(ast::Stmt::Savepoint {
                name: exact_name(txn.savepoint_name().unwrap_or_default()),
            }),
            TransactionStmtKind::TransStmtRelease => Ok(ast::Stmt::Release {
                name: exact_name(txn.savepoint_name().unwrap_or_default()),
            }),
            TransactionStmtKind::TransStmtRollbackTo => Ok(ast::Stmt::Rollback {
                tx_name: None,
                savepoint_name: Some(exact_name(txn.savepoint_name().unwrap_or_default())),
            }),
            _ => Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                format!("Unsupported transaction statement kind: {:?}", txn.kind()),
            )),
        }
    }

    fn translate_create_policy(
        &self,
        policy: View<'_, CreatePolicyStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        let table = policy
            .table()
            .ok_or_else(|| ParseError::internal_error("CREATE POLICY: missing table"))?;
        let command = match policy.cmd_name().unwrap_or_default() {
            "all" => ast::PolicyCommand::All,
            "select" => ast::PolicyCommand::Select,
            "insert" => ast::PolicyCommand::Insert,
            "update" => ast::PolicyCommand::Update,
            "delete" => ast::PolicyCommand::Delete,
            other => {
                return Err(ParseError::internal_error(format!(
                    "CREATE POLICY: unknown command {other}"
                )))
            }
        };
        // The condition is rewritten in a copy of the arena: the parse may only be read.
        let applied = |condition: NodeRef<'_>| {
            let mut tree = condition.ast().clone();
            let condition = crate::policy_condition::applied_condition(&mut tree, condition.id())?;
            self.translate_expr(built_node(&tree, condition)?)
                .map(Box::new)
        };
        let using_expr = policy.qual().map(applied).transpose()?;
        let check_expr = policy.with_check().map(applied).transpose()?;
        let using_sql = policy.qual().map(written_condition).transpose()?;
        let check_sql = policy.with_check().map(written_condition).transpose()?;
        Ok(ast::Stmt::CreatePolicy(Box::new(ast::CreatePolicy {
            policy_name: ast::Name::exact(policy.policy_name().unwrap_or_default().to_string()),
            tbl_name: self.qualified_name_from_range_var(table)?,
            permissive: policy.permissive(),
            command,
            roles: role_list(policy.roles(), "CREATE POLICY")?,
            using_expr,
            check_expr,
            using_sql,
            check_sql,
        })))
    }

    fn translate_alter_table(
        &self,
        alter: View<'_, AlterTableStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        use pg_ast::AlterTableType;

        let relation = alter
            .relation()
            .ok_or_else(|| ParseError::internal_error("ALTER TABLE missing table name"))?;
        let name = self.qualified_name_from_range_var(relation)?;

        if alter.cmds().len() > 1 {
            return Err(
                ParseError::not_supported("ALTER TABLE with multiple subcommands")
                    .with_hint("Run one ALTER TABLE statement per subcommand, in one transaction."),
            );
        }
        let cmd_node = alter
            .cmds()
            .first()
            .ok_or_else(|| ParseError::internal_error("ALTER TABLE missing command"))?;
        let cmd = match cmd_node {
            Some(NodeRef::AlterTableCmd(cmd)) => cmd,
            _ => {
                return Err(ParseError::internal_error(
                    "ALTER TABLE: unexpected command node",
                ));
            }
        };

        let subtype = cmd.subtype();
        // OWNER TO works on every relation kind, so ALTER VIEW, ALTER
        // MATERIALIZED VIEW, ALTER SEQUENCE and ALTER INDEX reach it too.
        if subtype == AlterTableType::AtChangeOwner {
            let kind = match alter.objtype() {
                pg_ast::ObjectType::ObjectTable => ast::RelationKind::Table,
                pg_ast::ObjectType::ObjectView => ast::RelationKind::View,
                pg_ast::ObjectType::ObjectMatview => ast::RelationKind::MaterializedView,
                pg_ast::ObjectType::ObjectSequence => ast::RelationKind::Sequence,
                pg_ast::ObjectType::ObjectIndex => ast::RelationKind::Index,
                other => {
                    return Err(ParseError::not_supported(format!(
                        "ALTER {} OWNER TO",
                        drop_object_type_name(other)
                    )))
                }
            };
            return Ok(ast::Stmt::AlterTable(ast::AlterTable {
                name,
                body: Self::translate_change_owner(cmd, kind, alter.missing_ok())?,
            }));
        }
        if alter.objtype() != pg_ast::ObjectType::ObjectTable {
            return Err(ParseError::not_supported(format!(
                "ALTER {}",
                drop_object_type_name(alter.objtype())
            )));
        }
        if alter.missing_ok() {
            return Err(ParseError::not_supported("ALTER TABLE IF EXISTS"));
        }
        if cmd.missing_ok() {
            return Err(ParseError::not_supported(format!(
                "ALTER TABLE {} IF [NOT] EXISTS",
                alter_subtype_name(subtype)
            )));
        }
        if cmd.behavior() == pg_ast::DropBehavior::DropCascade {
            let error = ParseError::not_supported(format!(
                "ALTER TABLE {} CASCADE",
                alter_subtype_name(subtype)
            ));
            return Err(if subtype == AlterTableType::AtDropColumn {
                error.with_hint("Drop the objects that depend on the column first, then drop the column without CASCADE.")
            } else {
                error
            });
        }

        let body = match subtype {
            AlterTableType::AtAddColumn => {
                let col_def = match cmd.def() {
                    Some(NodeRef::ColumnDef(cd)) => cd,
                    Some(_) => {
                        return Err(ParseError::internal_error("ADD COLUMN: expected ColumnDef"));
                    }
                    None => {
                        return Err(ParseError::internal_error(
                            "ADD COLUMN: missing column definition",
                        ));
                    }
                };
                // check_for_column_name_collision of tablecmds.c.
                reject_system_column_name(col_def.colname().unwrap_or_default())?;
                validate_generated_columns(
                    cmd.def().map(Some),
                    relation,
                    false,
                    &self.existing_generated_columns,
                )?;
                let col = self.translate_column_def(col_def)?;
                ast::AlterTableBody::AddColumn(col)
            }
            AlterTableType::AtDropColumn => {
                ast::AlterTableBody::DropColumn(exact_name(cmd.name().unwrap_or_default()))
            }
            AlterTableType::AtAlterColumnType => {
                // ALTER TABLE t ALTER COLUMN c TYPE new_type
                // Map to AlterColumn with the new column definition
                let col_def = match cmd.def() {
                    Some(NodeRef::ColumnDef(cd)) => cd,
                    Some(_) => {
                        return Err(ParseError::internal_error(
                            "ALTER COLUMN TYPE: expected ColumnDef",
                        ));
                    }
                    None => {
                        return Err(ParseError::internal_error(
                            "ALTER COLUMN TYPE: missing column definition",
                        ));
                    }
                };
                if col_def.raw_default().is_some() {
                    return Err(ParseError::not_supported("ALTER COLUMN TYPE ... USING"));
                }
                self.translate_column_def(col_def)?;
                return Err(ParseError::not_supported(
                    "ALTER TABLE ... ALTER COLUMN ... TYPE",
                ));
            }
            // FIXME(pg-alter-column): SET/DROP DEFAULT and SET/DROP NOT NULL change one column.
            // Core refuses ALTER COLUMN of a table whose text the dialect stores, and the
            // translator does not have the old column definition. Core ALTER COLUMN for such a
            // table and the stored definition in the translator replace these refusals.
            AlterTableType::AtColumnDefault => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "ALTER COLUMN SET/DROP DEFAULT is not supported",
                ));
            }
            AlterTableType::AtDropNotNull => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "ALTER COLUMN DROP NOT NULL is not supported",
                ));
            }
            AlterTableType::AtSetNotNull => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "ALTER COLUMN SET NOT NULL is not supported",
                ));
            }
            AlterTableType::AtAddConstraint => {
                let Some(NodeRef::Constraint(constraint)) = cmd.def() else {
                    return Err(ParseError::internal_error(
                        "ADD CONSTRAINT: expected Constraint",
                    ));
                };
                ast::AlterTableBody::AddConstraint(
                    self.translate_added_constraint(relation, constraint)?,
                )
            }
            AlterTableType::AtEnableRowSecurity => ast::AlterTableBody::EnableRowSecurity,
            AlterTableType::AtDisableRowSecurity => ast::AlterTableBody::DisableRowSecurity,
            AlterTableType::AtForceRowSecurity => {
                return Err(ParseError::not_supported(
                    "ALTER TABLE ... FORCE ROW LEVEL SECURITY",
                ));
            }
            AlterTableType::AtNoForceRowSecurity => {
                return Err(ParseError::not_supported(
                    "ALTER TABLE ... NO FORCE ROW LEVEL SECURITY",
                ));
            }
            _ => {
                let error = ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!(
                        "ALTER TABLE {} is not supported",
                        alter_subtype_name(subtype)
                    ),
                );
                return Err(
                    if matches!(
                        subtype,
                        AlterTableType::AtSetStatistics
                            | AlterTableType::AtSetStorage
                            | AlterTableType::AtSetCompression
                            | AlterTableType::AtClusterOn
                            | AlterTableType::AtDropCluster
                    ) {
                        error.with_hint(
                            "Remove this statement; it does not change the results of queries.",
                        )
                    } else {
                        error
                    },
                );
            }
        };

        Ok(ast::Stmt::AlterTable(ast::AlterTable { name, body }))
    }

    /// Translates the constraint that `ALTER TABLE ... ADD CONSTRAINT` adds to
    /// the table `relation`. The translator supports only UNIQUE, FOREIGN KEY
    /// and CHECK constraints.
    fn translate_added_constraint(
        &self,
        relation: View<'_, RangeVar>,
        constraint: View<'_, Constraint>,
    ) -> Result<ast::NamedTableConstraint, ParseError> {
        use pg_ast::ConstrType;

        let contype = constraint.contype();
        if !matches!(
            contype,
            ConstrType::ConstrUnique | ConstrType::ConstrForeign | ConstrType::ConstrCheck
        ) {
            return Err(ParseError::not_supported(format!(
                "ALTER TABLE ADD {}",
                constr_type_name(contype)
            )));
        }
        reject_constraint_attributes(constraint)?;
        let mut foreign_key_columns = Vec::new();
        let (table_constraint, columns, label) = match contype {
            ConstrType::ConstrUnique => {
                let columns = extract_key_columns(constraint.keys())?;
                (
                    Self::unique_constraint(&columns),
                    Some(columns.join("_")),
                    "key",
                )
            }
            ConstrType::ConstrForeign => {
                let fk = extract_foreign_key(constraint)?;
                foreign_key_columns = extract_key_columns(constraint.fk_attrs())?;
                let named = self.pg_fk_to_table_constraint(&fk, &foreign_key_columns);
                (
                    named.constraint,
                    Some(foreign_key_columns.join("_")),
                    "fkey",
                )
            }
            ConstrType::ConstrCheck => {
                let raw_expr = constraint
                    .raw_expr()
                    .ok_or_else(|| ParseError::internal_error("CHECK missing expression"))?;
                let check = ast::TableConstraint::Check {
                    expr: Box::new(self.translate_expr(raw_expr)?),
                    source: None,
                };
                (check, check_constraint_column(constraint), "check")
            }
            other => unreachable!("ADD CONSTRAINT {other:?} was refused above"),
        };
        let name =
            self.added_constraint_name(relation, constraint, contype, columns.as_deref(), label)?;
        // A foreign key action cannot write to a generated column, as in
        // CREATE TABLE. PostgreSQL checks this after the name.
        if foreign_key_columns
            .iter()
            .any(|column| self.existing_generated_columns.contains(column))
        {
            reject_foreign_key_actions_on_generated_column(constraint)?;
        }
        if constraint.conname().unwrap_or_default().is_empty() {
            self.chosen_constraint_names
                .borrow_mut()
                .push((constraint.location() as usize, name.clone()));
        }
        Ok(ast::NamedTableConstraint {
            name: Some(exact_name(name)),
            constraint: table_constraint,
        })
    }

    /// The name of the FOREIGN KEY or CHECK constraint `constraint` of the new
    /// table `relation`. If the statement gives a name, this is that name. If
    /// not, this is PostgreSQL's `<table>_<columns>_<label>`, with the first
    /// number that makes the name differ from `used_names`, the names of the
    /// other constraints of the statement, and from the names of the
    /// constraints of the schema. PostgreSQL's ChooseConstraintName looks in
    /// pg_constraint only, so the name can be the name of a relation.
    /// PostgreSQL makes the NOT NULL constraints after the CHECK constraints
    /// and before the foreign keys. So the default name of a foreign key
    /// avoids `not_null_names`, the names that the statement gives to NOT NULL
    /// constraints, and the default name of a CHECK does not.
    fn new_table_constraint_name(
        &self,
        relation: View<'_, RangeVar>,
        constraint: View<'_, Constraint>,
        columns: Option<String>,
        label: &str,
        used_names: &mut std::collections::HashSet<String>,
        not_null_names: &std::collections::HashSet<String>,
    ) -> String {
        if !constraint.conname().unwrap_or_default().is_empty() {
            return constraint.conname().unwrap_or_default().to_string();
        }
        let name = self.default_constraint_name(relation, columns.as_deref(), label, |name, _| {
            (label == "fkey" && not_null_names.contains(name))
                || !used_names.insert(name.to_string())
        });
        self.chosen_constraint_names
            .borrow_mut()
            .push((constraint.location() as usize, name.clone()));
        name
    }

    /// The name of a CHECK constraint of CREATE TABLE. An unnamed CHECK avoids only the
    /// earlier CHECK names and the schema's constraint names (AddRelationNewConstraints of
    /// heap.c), so a later constraint with the same name fails. `names` gets the name.
    fn new_check_name(
        &self,
        relation: View<'_, RangeVar>,
        constraint: View<'_, Constraint>,
        names: &mut ConstraintNames,
    ) -> String {
        let name = self.new_table_constraint_name(
            relation,
            constraint,
            check_constraint_column(constraint),
            "check",
            &mut names.checks,
            &names.not_null,
        );
        names.checks.insert(name.clone());
        names.used.insert(name.clone());
        name
    }

    /// The engine's UNIQUE table constraint on `columns`.
    fn unique_constraint(columns: &[String]) -> ast::TableConstraint {
        ast::TableConstraint::Unique {
            columns: columns
                .iter()
                .map(|column| ast::SortedColumn {
                    expr: Box::new(ast::Expr::Id(exact_name(column.as_str()))),
                    order: None,
                    nulls: None,
                })
                .collect(),
            conflict_clause: None,
        }
    }

    /// The name of the constraint of type `contype` that ALTER TABLE ADD
    /// CONSTRAINT adds to the table `relation`. If the statement gives a name,
    /// this is that name. If not, this is PostgreSQL's
    /// `<table>_<columns>_<label>`, with the first number that makes the name
    /// free in the schema. A UNIQUE constraint gives its name to its index, so
    /// the name must not be the name of a relation either.
    fn added_constraint_name(
        &self,
        relation: View<'_, RangeVar>,
        constraint: View<'_, Constraint>,
        contype: pg_ast::ConstrType,
        columns: Option<&str>,
        label: &str,
    ) -> Result<String, ParseError> {
        use pg_ast::ConstrType;

        if constraint.conname().unwrap_or_default().is_empty() {
            let is_index = contype == ConstrType::ConstrUnique;
            return Ok(
                self.default_constraint_name(relation, columns, label, |_, name_use| {
                    is_index && name_use.relation
                }),
            );
        }
        let name = constraint.conname().unwrap_or_default();
        // PostgreSQL checks the name of a foreign key before its parent table.
        // It checks the name of a UNIQUE or CHECK constraint after the columns
        // and the expression. So for these constraints, the PostgreSQL catalog
        // checks the name when the engine adds the constraint.
        if contype == ConstrType::ConstrForeign && self.name_use(relation, name).constraint_of_table
        {
            let table = bare_table_name(relation.relname().unwrap_or_default());
            return Err(ParseError::sqlstate(
                ERRCODE_DUPLICATE_OBJECT,
                format!("constraint \"{name}\" for relation \"{table}\" already exists"),
            ));
        }
        Ok(name.to_string())
    }

    /// PostgreSQL's default name `<table>_<columns>_<label>` of a constraint
    /// of the table `relation`, with the first number for which no constraint
    /// of the schema has the name and `is_taken` returns false. `is_taken`
    /// gets each name with what the schema uses the name for.
    fn default_constraint_name(
        &self,
        relation: View<'_, RangeVar>,
        columns: Option<&str>,
        label: &str,
        mut is_taken: impl FnMut(&str, NameUse) -> bool,
    ) -> String {
        let table = bare_table_name(relation.relname().unwrap_or_default());
        available_object_name(table, columns, label, |name| {
            let name_use = self.name_use(relation, name);
            Ok::<_, std::convert::Infallible>(name_use.constraint || is_taken(name, name_use))
        })
        .unwrap_or_else(|never| match never {})
    }

    /// What the schema of the table `relation` uses `name` for. Nothing when
    /// the translator knows nothing about the schema.
    fn name_use(&self, relation: View<'_, RangeVar>, name: &str) -> NameUse {
        let schema = (!relation.schemaname().unwrap_or_default().is_empty())
            .then_some(relation.schemaname().unwrap_or_default());
        self.constraint_name_use
            .as_ref()
            .map_or_else(NameUse::default, |name_use| {
                name_use(schema, relation.relname().unwrap_or_default(), name)
            })
    }

    /// Translates the `OWNER TO` subcommand of `ALTER TABLE`, `ALTER VIEW`,
    /// `ALTER MATERIALIZED VIEW`, `ALTER SEQUENCE` and `ALTER INDEX`.
    fn translate_change_owner(
        cmd: View<'_, AlterTableCmd>,
        kind: ast::RelationKind,
        if_exists: bool,
    ) -> Result<ast::AlterTableBody, ParseError> {
        use pg_ast::RoleSpecType;

        let Some(new_owner) = cmd.newowner() else {
            return Err(ParseError::internal_error("OWNER TO: missing role"));
        };
        let role = match new_owner.roletype() {
            RoleSpecType::RolespecCstring => {
                ast::RoleSpec::Name(new_owner.rolename().unwrap_or_default().to_string())
            }
            RoleSpecType::RolespecCurrentRole | RoleSpecType::RolespecCurrentUser => {
                ast::RoleSpec::CurrentRole
            }
            RoleSpecType::RolespecSessionUser => ast::RoleSpec::SessionUser,
            _ => {
                return Err(ParseError::sqlstate(
                    ERRCODE_UNDEFINED_OBJECT,
                    "role \"public\" does not exist",
                ))
            }
        };
        Ok(ast::AlterTableBody::OwnerTo {
            kind,
            role,
            if_exists,
        })
    }

    fn translate_rename_stmt(&self, rename: View<'_, RenameStmt>) -> Result<ast::Stmt, ParseError> {
        use pg_ast::ObjectType;

        let rename_type = rename.rename_type();
        if !matches!(
            rename_type,
            ObjectType::ObjectTable | ObjectType::ObjectColumn
        ) {
            // FIXME(pg-dependencies): stored tables name a user type by schema and name, so
            // a rename would break them. pg_depend, or stored oids, replace this.
            return Err(ParseError::not_supported(renamed_object_name(rename_type)));
        }

        let relation = rename
            .relation()
            .ok_or_else(|| ParseError::internal_error("RENAME missing relation"))?;
        let name = self.qualified_name_from_range_var(relation)?;

        if rename.missing_ok() {
            return Err(ParseError::not_supported("ALTER ... IF EXISTS ... RENAME"));
        }
        if rename_type == ObjectType::ObjectColumn
            && rename.relation_type() != ObjectType::ObjectTable
        {
            return Err(ParseError::not_supported(format!(
                "ALTER {} ... RENAME COLUMN",
                drop_object_type_name(rename.relation_type())
            )));
        }

        match rename_type {
            ObjectType::ObjectTable => {
                let new_name = exact_name(rename.newname().unwrap_or_default());
                Ok(ast::Stmt::AlterTable(ast::AlterTable {
                    name,
                    body: ast::AlterTableBody::RenameTo(new_name),
                }))
            }
            ObjectType::ObjectColumn => {
                let old = exact_name(rename.subname().unwrap_or_default());
                let new = exact_name(rename.newname().unwrap_or_default());
                Ok(ast::Stmt::AlterTable(ast::AlterTable {
                    name,
                    body: ast::AlterTableBody::RenameColumn { old, new },
                }))
            }
            _ => unreachable!("only tables and columns reach here"),
        }
    }

    /// Translate a PG ColumnDef to a Turso ColumnDefinition AST node.
    fn translate_column_def(
        &self,
        col_def: View<'_, ColumnDef>,
    ) -> Result<ast::ColumnDefinition, ParseError> {
        use pg_ast::ConstrType;

        let col_name = exact_name(col_def.colname().unwrap_or_default());

        let (col_type, serial_type) = self.translate_column_type(col_def)?;
        if let Some(serial_type) = serial_type {
            let serial_name = col_def
                .type_name()
                .and_then(|type_name| type_name.names().first())
                .flatten()
                .and_then(string_value)
                .unwrap_or("serial");
            return Err(
                ParseError::not_supported(format!("{serial_name} in ALTER TABLE")).with_hint(format!(
                    "Create a sequence, add the column as {} NOT NULL DEFAULT nextval('seq'), then run ALTER SEQUENCE ... OWNED BY.",
                    serial_type.name()
                )),
            );
        }

        let mut constraints = Vec::new();
        constraints.extend(column_collation(col_def)?);
        let mut not_null_conname: Option<&str> = None;
        let mut has_not_null = false;
        for constraint_node in col_def.constraints() {
            let Some(NodeRef::Constraint(constraint)) = constraint_node else {
                return Err(ParseError::internal_error(
                    "unexpected column constraint node",
                ));
            };
            reject_constraint_attributes(constraint)?;
            let contype = constraint.contype();
            let constraint_ast = match contype {
                ConstrType::ConstrNotnull => {
                    record_not_null_name(&mut not_null_conname, constraint)?;
                    // A column has one NOT NULL constraint.
                    let first = !has_not_null;
                    has_not_null = true;
                    first.then_some(ast::ColumnConstraint::NotNull {
                        nullable: false,
                        conflict_clause: None,
                    })
                }
                ConstrType::ConstrDefault => {
                    let raw_expr = constraint
                        .raw_expr()
                        .ok_or_else(|| ParseError::internal_error("DEFAULT missing expression"))?;
                    Some(ast::ColumnConstraint::Default(Box::new(
                        self.translate_expr(raw_expr)?,
                    )))
                }
                ConstrType::ConstrGenerated => {
                    Some(self.translate_generated_constraint(constraint)?.constraint)
                }
                ConstrType::ConstrNull
                | ConstrType::ConstrAttrNotDeferrable
                | ConstrType::ConstrAttrImmediate => None,
                other => {
                    let error = ParseError::not_supported(format!(
                        "column constraint {} in ALTER TABLE",
                        constr_type_name(other)
                    ));
                    return Err(if other == ConstrType::ConstrUnique {
                        error.with_hint("Add the column, then run CREATE UNIQUE INDEX on it.")
                    } else {
                        error
                    });
                }
            };
            if let Some(c) = constraint_ast {
                constraints.push(ast::NamedColumnConstraint {
                    name: None,
                    constraint: c,
                });
            }
        }
        // The PostgreSQL catalog reads the name of the NOT NULL constraint
        // from the definition.
        for constraint in &mut constraints {
            if matches!(constraint.constraint, ast::ColumnConstraint::NotNull { .. }) {
                constraint.name = not_null_conname.map(exact_name);
            }
        }

        Ok(ast::ColumnDefinition {
            col_name,
            col_type: Some(col_type),
            constraints,
        })
    }

    fn translate_create_index(&self, idx: View<'_, IndexStmt>) -> Result<ast::Stmt, ParseError> {
        let relation = idx
            .relation()
            .ok_or_else(|| ParseError::internal_error("CREATE INDEX missing table name"))?;
        let tbl_name = exact_name(relation.relname().unwrap_or_default());

        if !idx.access_method().unwrap_or_default().is_empty()
            && !idx
                .access_method()
                .unwrap_or_default()
                .eq_ignore_ascii_case("btree")
        {
            let error = ParseError::not_supported(format!(
                "CREATE INDEX ... USING {}",
                idx.access_method().unwrap_or_default()
            ));
            return Err(
                if ["hash", "brin"].contains(&idx.access_method().unwrap_or_default()) {
                    error.with_hint("Remove the USING clause to create a B-tree index.")
                } else {
                    error
                },
            );
        }
        if !idx.index_including_params().is_empty() {
            return Err(ParseError::not_supported("CREATE INDEX ... INCLUDE").with_hint("Remove the INCLUDE clause. On an index that is not UNIQUE you can instead add the columns to the end of the index key."));
        }
        if idx.nulls_not_distinct() {
            return Err(ParseError::not_supported("NULLS NOT DISTINCT"));
        }
        reject_table_storage_clauses(idx.options(), idx.table_space().unwrap_or_default(), "")?;
        if !relation.catalogname().unwrap_or_default().is_empty() {
            return Err(ParseError::not_supported("a cross-database reference"));
        }
        // SQLite names the database on the index, not on the table, and
        // looks the table up there.
        let idx_name = if relation.schemaname().unwrap_or_default().is_empty() {
            ast::QualifiedName::single(exact_name(idx.idxname().unwrap_or_default()))
        } else {
            ast::QualifiedName::fullname(
                exact_name(schema_qualifier(relation.schemaname().unwrap_or_default())?),
                exact_name(idx.idxname().unwrap_or_default()),
            )
        };

        let (columns, where_clause) = self.translate_index_parts(idx)?;

        Ok(ast::Stmt::CreateIndex {
            unique: idx.unique(),
            if_not_exists: idx.if_not_exists(),
            idx_name,
            tbl_name,
            using: None,
            columns,
            with_clause: vec![],
            where_clause,
        })
    }

    fn translate_index_parts(
        &self,
        idx: View<'_, IndexStmt>,
    ) -> Result<(Vec<ast::SortedColumn>, Option<Box<ast::Expr>>), ParseError> {
        let mut columns = Vec::new();
        for param_node in idx.index_params() {
            let Some(NodeRef::IndexElem(elem)) = param_node else {
                return Err(ParseError::internal_error(
                    "CREATE INDEX: unexpected index element",
                ));
            };
            reject_index_elem_clauses(elem, "CREATE INDEX")?;
            let expr = if !elem.name().unwrap_or_default().is_empty() {
                ast::Expr::Id(exact_name(elem.name().unwrap_or_default()))
            } else if let Some(ref expr_node) = elem.expr() {
                reject_string_constant_index_key(*expr_node)?;
                self.translate_expr(*expr_node)?
            } else {
                return Err(ParseError::internal_error(
                    "CREATE INDEX: index element has no name or expression",
                ));
            };
            // `s COLLATE "C"` is the key `s` in the order of "C".
            let expr = match elem.collation() {
                names if names.is_empty() => Box::new(expr),
                names => Box::new(ast::Expr::Collate(Box::new(expr), collation_name(names)?)),
            };

            let order = match elem.ordering() {
                pg_ast::SortByDir::SortbyAsc => Some(ast::SortOrder::Asc),
                pg_ast::SortByDir::SortbyDesc => Some(ast::SortOrder::Desc),
                _ => None,
            };

            let nulls = Self::translate_nulls_order(elem.nulls_ordering(), order);
            columns.push(ast::SortedColumn { expr, order, nulls });
        }

        let where_clause = if let Some(wc) = idx.where_clause() {
            Some(Box::new(self.translate_expr(wc)?))
        } else {
            None
        };

        Ok((columns, where_clause))
    }

    fn translate_drop(&self, drop: View<'_, DropStmt>) -> Result<ast::Stmt, ParseError> {
        use pg_ast::ObjectType;

        let remove_type = drop.remove_type();
        if remove_type == ObjectType::ObjectPolicy {
            return translate_drop_policy(drop);
        }
        if matches!(
            remove_type,
            ObjectType::ObjectFunction | ObjectType::ObjectProcedure | ObjectType::ObjectRoutine
        ) {
            return Err(ParseError::not_supported(format!(
                "DROP {}",
                drop_object_type_name(remove_type)
            )));
        }

        if matches!(
            remove_type,
            ObjectType::ObjectType | ObjectType::ObjectDomain
        ) {
            return Err(ParseError::internal_error(
                "the frontend runs DROP TYPE and DROP DOMAIN itself",
            ));
        }

        if drop.behavior() == pg_ast::DropBehavior::DropCascade {
            return Err(ParseError::not_supported(format!(
                "DROP {} ... CASCADE",
                drop_object_type_name(remove_type)
            )));
        }
        if drop.objects().len() > 1 {
            return Err(ParseError::not_supported(format!(
                "DROP {} of several objects",
                drop_object_type_name(remove_type)
            ))
            .with_hint("Run one DROP statement per object."));
        }
        let obj_node = drop
            .objects()
            .first()
            .ok_or_else(|| ParseError::internal_error("DROP missing object name"))?;

        let qualified_name = match obj_node {
            Some(NodeRef::List(list)) => {
                let names = extract_key_columns(list.items())?;
                match names.as_slice() {
                    [] => return Err(ParseError::internal_error("DROP: empty name list")),
                    [name] => ast::QualifiedName::single(exact_name(name.clone())),
                    [schema, name] => ast::QualifiedName::fullname(
                        exact_name(schema_qualifier(schema)?),
                        exact_name(name.clone()),
                    ),
                    _ => return Err(ParseError::not_supported("a cross-database reference")),
                }
            }
            Some(NodeRef::String(s)) => ast::QualifiedName::single(exact_name(s.sval())),
            _ => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "DROP: unexpected object format",
                ));
            }
        };

        match remove_type {
            ObjectType::ObjectTable => Ok(ast::Stmt::DropTable {
                if_exists: drop.missing_ok(),
                tbl_name: qualified_name,
            }),
            ObjectType::ObjectIndex => Ok(ast::Stmt::DropIndex {
                if_exists: drop.missing_ok(),
                idx_name: qualified_name,
            }),
            ObjectType::ObjectView | ObjectType::ObjectMatview => Ok(ast::Stmt::DropView {
                if_exists: drop.missing_ok(),
                view_name: qualified_name,
            }),
            ObjectType::ObjectSequence => Ok(ast::Stmt::DropSequence {
                if_exists: drop.missing_ok(),
                seq_name: qualified_name,
            }),
            _ => Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                format!(
                    "DROP {} is not supported",
                    drop_object_type_name(remove_type)
                ),
            )),
        }
    }

    fn translate_truncate(
        &self,
        truncate: View<'_, TruncateStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        check_truncate_options(truncate)?;
        // The frontend runs a TRUNCATE of several tables as one TRUNCATE for
        // each (try_extract_truncate), but the dialect's parse hook, which
        // core's prepare calls, translates the statement as written.
        if truncate.relations().len() > 1 {
            return Err(ParseError::not_supported("TRUNCATE of several tables"));
        }
        let relation = truncate
            .relations()
            .first()
            .and_then(|n| match n {
                Some(NodeRef::RangeVar(rv)) => Some(rv),
                _ => None,
            })
            .ok_or_else(|| ParseError::internal_error("TRUNCATE: missing table name"))?;
        let tbl_name = self.qualified_name_from_range_var(relation)?;
        Ok(ast::Stmt::Delete {
            with: None,
            tbl_name,
            indexed: None,
            where_clause: None,
            returning: vec![],
            truncate: true,
        })
    }

    fn translate_create_view(&self) -> Result<ast::Stmt, ParseError> {
        Err(ParseError::not_supported("CREATE VIEW")
            .with_hint("Write the query out where you would use the view."))
    }

    /// Translates CREATE TABLE AS, and refuses CREATE MATERIALIZED VIEW (same parse node).
    fn translate_create_table_as(
        &self,
        ctas: View<'_, CreateTableAsStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        use pg_ast::ObjectType;

        let objtype = ctas.objtype();
        match objtype {
            ObjectType::ObjectTable => {}
            ObjectType::ObjectMatview => {
                // FIXME(pg-matview): core keeps a materialized view up to date on each write.
                // PostgreSQL fills it only at CREATE and REFRESH. A relkind 'm' relation replaces this.
                return Err(ParseError::not_supported("CREATE MATERIALIZED VIEW"));
            }
            _ => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "CREATE TABLE AS: unsupported object type",
                ));
            }
        }

        let into_clause = ctas
            .into()
            .ok_or_else(|| ParseError::internal_error("CREATE TABLE AS: missing INTO clause"))?;

        let query_node = ctas
            .query()
            .ok_or_else(|| ParseError::internal_error("CREATE TABLE AS: missing query"))?;
        let select_stmt = match query_node {
            NodeRef::SelectStmt(s) => s,
            _ => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "CREATE TABLE AS: expected SELECT statement",
                ));
            }
        };
        self.translate_ctas_table(into_clause, select_stmt, ctas.if_not_exists())
    }

    /// Translate CREATE TABLE AS / SELECT INTO into Turso's
    /// `CREATE TABLE ... AS SELECT`. The new table's schema is derived from
    fn translate_ctas_table(
        &self,
        into_clause: View<'_, IntoClause>,
        select_stmt: View<'_, SelectStmt>,
        if_not_exists: bool,
    ) -> Result<ast::Stmt, ParseError> {
        let relation = into_clause
            .rel()
            .ok_or_else(|| ParseError::internal_error("CREATE TABLE AS: missing table name"))?;
        let tbl_name = self.qualified_name_from_range_var(relation)?;
        reject_into_clause(into_clause, relation, "CREATE TABLE AS")?;

        // The engine names the new table's columns after the SELECT's output
        // columns and has no way to override them, so reject an explicit
        // column list rather than silently misname columns.
        if !into_clause.col_names().is_empty() {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "CREATE TABLE AS: explicit column list is not supported",
            ));
        }

        let mut select = self.translate_select(select_stmt)?;

        // WITH NO DATA: create the table from the SELECT's shape without
        // copying rows. LIMIT 0 keeps schema derivation intact while
        // guaranteeing an empty result.
        if into_clause.skip_data() {
            select.limit = Some(ast::Limit {
                expr: Box::new(ast::Expr::Literal(ast::Literal::Numeric("0".into()))),
                offset: None,
            });
        }

        Ok(ast::Stmt::CreateTable {
            temporary: false,
            if_not_exists,
            tbl_name,
            body: ast::CreateTableBody::AsSelect(select),
        })
    }

    /// Translate top-level `SELECT ... INTO table FROM ...`, which PG parses
    /// as a SelectStmt carrying an IntoClause and treats as CREATE TABLE AS.
    fn translate_select_into(&self, select: View<'_, SelectStmt>) -> Result<ast::Stmt, ParseError> {
        let into_clause = select.into_clause().expect("caller checked into_clause");
        // The query is the statement without its INTO, in a copy of the
        // tree: ids name the same nodes in both.
        let mut tree = select.ast().clone();
        tree.get_mut(select.id()).into_clause = None;
        let inner = View::new(&tree, select.id())
            .ok_or_else(|| ParseError::internal_error("SELECT INTO: missing query"))?;
        self.translate_ctas_table(into_clause, inner, false)
    }

    fn translate_insert(&self, insert: View<'_, InsertStmt>) -> Result<ast::Stmt, ParseError> {
        // Extract table name
        let relation = insert
            .relation()
            .ok_or_else(|| ParseError::internal_error("INSERT missing target table"))?;
        let tbl_name = self.qualified_name_from_range_var(relation)?;

        // Extract column names (empty means "all columns" in positional INSERT)
        let columns: Vec<ast::Name> = insert
            .cols()
            .iter()
            .map(|col_node| match col_node {
                Some(NodeRef::ResTarget(res_target)) if res_target.indirection().is_empty() => {
                    Ok(exact_name(res_target.name().unwrap_or_default()))
                }
                Some(NodeRef::ResTarget(_)) => Err(ParseError::not_supported(
                    "INSERT into an array element or composite field",
                )),
                _ => Err(ParseError::internal_error(
                    "INSERT: unexpected column list item",
                )),
            })
            .collect::<Result<_, _>>()?;
        reject_duplicate_columns(
            columns.iter().map(|c| c.as_str()),
            "INSERT",
            ERRCODE_DUPLICATE_COLUMN,
        )?;
        let overriding_system_value = match insert.r#override() {
            pg_ast::OverridingKind::OverridingUserValue => {
                return Err(ParseError::not_supported(
                        "INSERT ... OVERRIDING USER VALUE",
                    ).with_hint("List the table's columns without the identity column, and leave out its value: INSERT INTO t (col, ...) VALUES (...)."));
            }
            pg_ast::OverridingKind::OverridingSystemValue => true,
            _ => false,
        };
        let has_explicit_columns = !columns.is_empty();

        // Translate ON CONFLICT clause (upsert)
        let upsert = self.translate_on_conflict(insert.on_conflict_clause())?;

        let Some(select_stmt_node) = insert.select_stmt() else {
            if upsert.is_some() {
                return Err(ParseError::not_supported(
                    "ON CONFLICT on INSERT ... DEFAULT VALUES",
                ));
            }
            return Ok(ast::Stmt::Insert {
                overriding_system_value,
                default_columns: vec![],
                with: self.translate_with_clause(insert.with_clause())?,
                or_conflict: None,
                tbl_name,
                columns,
                body: ast::InsertBody::DefaultValues,
                returning: self.translate_returning(
                    insert.returning_clause(),
                    relation,
                    ListRef::new(relation.ast(), pg_ast::ListId::NIL),
                )?,
            });
        };

        let select_stmt = match Some(select_stmt_node) {
            Some(NodeRef::SelectStmt(select)) => select,
            _ => {
                return Err(ParseError::internal_error(
                    "INSERT body is not a SelectStmt",
                ));
            }
        };

        let mut default_columns = Vec::new();
        let (body, columns) = if !select_stmt.values_lists().is_empty() {
            if !select_stmt.sort_clause().is_empty()
                || select_stmt.limit_count().is_some()
                || select_stmt.limit_offset().is_some()
                || !select_stmt.locking_clause().is_empty()
            {
                return Err(ParseError::not_supported(
                    "ORDER BY, LIMIT or OFFSET on INSERT ... VALUES",
                )
                .with_hint(
                    "Write INSERT ... SELECT * FROM (VALUES ...) AS v ORDER BY ... LIMIT n.",
                ));
            }
            // VALUES clause — compute which columns are DEFAULT in ALL rows.
            let (rows, default_mask) =
                self.translate_values(select_stmt.values_lists(), has_explicit_columns)?;
            // Strip columns that use DEFAULT in every row. The INSERT still
            // needs the INSERT privilege on them, as in PostgreSQL.
            let mut filtered_columns: Vec<ast::Name> = Vec::new();
            for (i, column) in columns.into_iter().enumerate() {
                if default_mask.get(i).copied().unwrap_or(false) {
                    default_columns.push(column);
                } else {
                    filtered_columns.push(column);
                }
            }
            // If ALL named columns are DEFAULT, use DEFAULT VALUES.
            // But only when the INSERT had explicit column names — an empty
            // column list means "all columns" (positional VALUES), not defaults.
            if filtered_columns.is_empty() && has_explicit_columns {
                if select_stmt.values_lists().len() > 1 {
                    return Err(ParseError::not_supported(
                        "INSERT of several rows whose values are all DEFAULT",
                    )
                    .with_hint("Run one INSERT ... DEFAULT VALUES per row."));
                }
                if upsert.is_some() {
                    return Err(ParseError::not_supported(
                        "ON CONFLICT on an INSERT whose values are all DEFAULT",
                    ));
                }
                (ast::InsertBody::DefaultValues, filtered_columns)
            } else {
                let select = ast::Select {
                    with: self.translate_with_clause(select_stmt.with_clause())?,
                    body: ast::SelectBody {
                        select: ast::OneSelect::Values(rows),
                        compounds: vec![],
                    },
                    order_by: vec![],
                    limit: None,
                };
                (ast::InsertBody::Select(select, upsert), filtered_columns)
            }
        } else if is_set_operation(select_stmt) || !select_stmt.distinct_clause().is_empty() {
            // PostgreSQL's transformInsertStmt types the source like a SELECT of its own and
            // then casts each output column to its target column. A subquery in FROM gives the
            // set operation or DISTINCT its column types first, so `SELECT 1.4 UNION SELECT 1.2`
            // and `SELECT DISTINCT x FROM (VALUES (1.4), (1.2)) v(x)` insert two rows into an
            // int4 column, as in PostgreSQL.
            let select = ast::Select {
                with: None,
                body: ast::SelectBody {
                    select: ast::OneSelect::Select {
                        distinctness: None,
                        columns: vec![ast::ResultColumn::Star],
                        from: Some(ast::FromClause {
                            select: Box::new(ast::SelectTable::Select {
                                select: self.translate_select(select_stmt)?,
                                alias: None,
                                lateral: false,
                                set_operation_input: false,
                            }),
                            joins: vec![],
                        }),
                        where_clause: None,
                        group_by: None,
                        window_clause: vec![],
                    },
                    compounds: vec![],
                },
                order_by: vec![],
                limit: None,
            };
            (ast::InsertBody::Select(select, upsert), columns)
        } else {
            // INSERT ... SELECT
            let select = self.translate_select(select_stmt)?;
            (ast::InsertBody::Select(select, upsert), columns)
        };

        let returning = self.translate_returning(
            insert.returning_clause(),
            relation,
            ListRef::new(relation.ast(), pg_ast::ListId::NIL),
        )?;
        let with = self.translate_with_clause(insert.with_clause())?;

        Ok(ast::Stmt::Insert {
            overriding_system_value,
            default_columns,
            with,
            or_conflict: None,
            tbl_name,
            columns,
            body,
            returning,
        })
    }

    /// Translate VALUES lists, returning both the translated rows and a bitmask of
    /// which column positions contain DEFAULT in every row. When `strip_defaults` is set
    /// these positions are left out of the rows, and should be stripped from the INSERT
    /// column list too — omitting the column achieves the same effect.
    // The Box<Expr> is required by ast::OneSelect::Values(Vec<Vec<Box<Expr>>>)
    #[allow(clippy::vec_box, clippy::type_complexity)]
    fn translate_values(
        &self,
        values_lists: ListRef<'_>,
        strip_defaults: bool,
    ) -> Result<(Vec<Vec<Box<ast::Expr>>>, Vec<bool>), ParseError> {
        let mut expected_len: Option<usize> = None;
        // First pass: compute the default mask across ALL rows.
        // A column is "all defaults" only if every row has DEFAULT for that position.
        let mut default_mask: Vec<bool> = Vec::new();
        for (row_idx, row_node) in values_lists.iter().enumerate() {
            if let Some(NodeRef::List(list)) = row_node {
                if let Some(expected_len) = expected_len {
                    if list.items().len() != expected_len {
                        return Err(ParseError::syntax_error(
                            "VALUES lists must all be the same length",
                        ));
                    }
                } else {
                    expected_len = Some(list.items().len());
                }

                if row_idx == 0 {
                    default_mask = list
                        .items()
                        .iter()
                        .map(|item| matches!(item, Some(NodeRef::SetToDefault(_))))
                        .collect();
                } else {
                    for (i, item) in list.items().iter().enumerate() {
                        if let Some(mask) = default_mask.get_mut(i) {
                            if !matches!(item, Some(NodeRef::SetToDefault(_))) {
                                *mask = false;
                            }
                        }
                    }
                }
            }
        }

        if !strip_defaults {
            default_mask.clear();
        }

        // Second pass: translate values, filtering out all-default columns.
        // Columns with DEFAULT in only some rows emit NULL (via translate_expr).
        let mut rows = Vec::new();
        for row_node in values_lists.iter() {
            match row_node {
                Some(NodeRef::List(list)) => {
                    let row: Vec<Box<ast::Expr>> = list
                        .items()
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| !default_mask.get(*i).copied().unwrap_or(false))
                        .map(|(_, item)| {
                            refuse_star_to_expand(item, "a VALUES row")?;
                            Ok(Box::new(self.translate_expr(expression_node(item)?)?))
                        })
                        .collect::<Result<Vec<_>, ParseError>>()?;
                    rows.push(row);
                }
                _ => {
                    return Err(ParseError::internal_error("Expected list in VALUES clause"));
                }
            }
        }

        Ok((rows, default_mask))
    }

    fn translate_update(&self, update: View<'_, UpdateStmt>) -> Result<ast::Stmt, ParseError> {
        // Extract table name
        let relation = update
            .relation()
            .ok_or_else(|| ParseError::internal_error("UPDATE missing target table"))?;
        let tbl_name = self.qualified_name_from_range_var(relation)?;

        // Extract SET assignments from target_list
        // Each ResTarget has name (column) and val (expression)
        let mut sets = Vec::new();
        for target_node in update.target_list() {
            match target_node {
                Some(NodeRef::ResTarget(res_target)) => {
                    if !res_target.indirection().is_empty() {
                        return Err(ParseError::not_supported(
                            "UPDATE of an array element or composite field",
                        ));
                    }
                    let val = res_target.val().ok_or_else(|| {
                        ParseError::internal_error("SET assignment missing value")
                    })?;
                    self.push_set(
                        &mut sets,
                        exact_name(res_target.name().unwrap_or_default()),
                        val,
                    )?;
                }
                _ => {
                    return Err(ParseError::internal_error(
                        "Unexpected node in UPDATE SET clause",
                    ));
                }
            }
        }

        reject_duplicate_columns(
            sets.iter()
                .flat_map(|s| s.col_names.iter().map(|n| n.as_str())),
            "UPDATE",
            ERRCODE_SYNTAX_ERROR,
        )?;

        // Translate WHERE clause
        let where_clause = if let Some(where_node) = update.where_clause() {
            Some(Box::new(self.translate_expr(where_node)?))
        } else {
            None
        };

        // Translate FROM clause (PG extension: UPDATE ... FROM ...)
        let from = if !update.from_clause().is_empty() {
            if let Some(error) = lateral_reference_to_update_target(update.from_clause(), relation)
            {
                return Err(error);
            }
            Some(self.translate_from_items(update.from_clause())?)
        } else {
            None
        };

        if !update.from_clause().is_empty()
            && update
                .returning_clause()
                .is_some_and(|clause| clause.exprs().iter().any(is_bare_star))
        {
            return Err(ParseError::not_supported("RETURNING * on UPDATE ... FROM").with_hint("Use RETURNING t.*. Columns of the tables in FROM cannot be returned; read them with a separate SELECT."));
        }
        let returning =
            self.translate_returning(update.returning_clause(), relation, update.from_clause())?;
        let with = self.translate_with_clause(update.with_clause())?;

        Ok(ast::Stmt::Update(ast::Update {
            with,
            or_conflict: None,
            tbl_name,
            indexed: None,
            sets,
            from,
            where_clause,
            returning,
        }))
    }

    fn translate_delete(&self, delete: View<'_, DeleteStmt>) -> Result<ast::Stmt, ParseError> {
        // Extract table name
        let relation = delete
            .relation()
            .ok_or_else(|| ParseError::internal_error("DELETE missing target table"))?;
        let tbl_name = self.qualified_name_from_range_var(relation)?;

        if !delete.using_clause().is_empty() {
            return Err(ParseError::not_supported("DELETE ... USING")
                .with_hint("Use DELETE ... WHERE EXISTS (SELECT 1 FROM ... WHERE ...)."));
        }

        // Translate WHERE clause
        let where_clause = if let Some(where_node) = delete.where_clause() {
            Some(Box::new(self.translate_expr(where_node)?))
        } else {
            None
        };

        let returning = self.translate_returning(
            delete.returning_clause(),
            relation,
            ListRef::new(relation.ast(), pg_ast::ListId::NIL),
        )?;
        let with = self.translate_with_clause(delete.with_clause())?;

        Ok(ast::Stmt::Delete {
            with,
            tbl_name,
            indexed: None,
            where_clause,
            returning,
            truncate: false,
        })
    }

    fn translate_select(&self, select: View<'_, SelectStmt>) -> Result<ast::Select, ParseError> {
        // Top-level SELECT INTO is intercepted (and its IntoClause stripped)
        // before translation, so an INTO seen here is in a nested position,
        // which PG rejects during parse analysis.
        if select.into_clause().is_some() {
            return Err(ParseError::syntax_error(
                "SELECT ... INTO is not allowed here",
            ));
        }

        if !select.locking_clause().is_empty() {
            return Err(ParseError::not_supported(
                "SELECT ... FOR UPDATE / FOR SHARE",
            ));
        }

        if is_set_operation(select) {
            return self.translate_set_operation(select);
        }

        // VALUES clause: standalone VALUES (1,'a'), (2,'b') ...
        if is_values(select) {
            let body = ast::SelectBody {
                select: ast::OneSelect::Values(
                    self.translate_values(select.values_lists(), false)?.0,
                ),
                compounds: vec![],
            };
            let order_by = self.translate_select_order_by(select.sort_clause())?;
            let limit = self.translate_select_limit(select)?;
            let with = self.translate_with_clause(select.with_clause())?;
            return Ok(ast::Select {
                with,
                body,
                order_by,
                limit,
            });
        }

        // Regular SELECT — translate FROM, columns, WHERE, GROUP BY, HAVING, ORDER BY, LIMIT
        let from_clause = if !select.from_clause().is_empty() {
            Some(self.translate_from_items(select.from_clause())?)
        } else {
            None
        };

        let target_list = select.target_list();
        if target_list.is_empty() {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "SELECT requires at least one column or expression".to_string(),
            ));
        }

        let result_columns = self.translate_target_list(target_list)?;

        let where_clause = if let Some(where_clause) = select.where_clause() {
            Some(self.translate_expr(where_clause)?)
        } else {
            None
        };

        let order_by = self.translate_select_order_by(select.sort_clause())?;

        let distinctness = self.translate_distinct_clause(select)?;

        let group_by = self.translate_group_by(select.group_clause(), select.having_clause())?;

        let window_clause = self.translate_window_clause(select.window_clause())?;

        let limit = self.translate_select_limit(select)?;

        let one_select = ast::OneSelect::Select {
            distinctness,
            columns: result_columns,
            from: from_clause,
            where_clause: where_clause.map(Box::new),
            group_by,
            window_clause,
        };

        let select_body = ast::SelectBody {
            select: one_select,
            compounds: vec![],
        };

        let with = self.translate_with_clause(select.with_clause())?;

        Ok(ast::Select {
            with,
            body: select_body,
            order_by,
            limit,
        })
    }

    /// Translates a set operation to a list that core runs from the left. A right input that is
    /// itself a set operation becomes a subquery in FROM, so its columns get types first.
    /// Example: `SELECT 1 UNION (SELECT 2 EXCEPT SELECT 3)`.
    fn translate_set_operation(
        &self,
        select: View<'_, SelectStmt>,
    ) -> Result<ast::Select, ParseError> {
        let mut right_operands = Vec::new();
        let mut leftmost = select;
        loop {
            let operator = compound_operator(leftmost)?;
            let (Some(larg), Some(rarg)) = (leftmost.larg(), leftmost.rarg()) else {
                return Err(ParseError::internal_error(
                    "set operation is missing an operand".to_string(),
                ));
            };
            right_operands.push((operator, rarg));
            leftmost = larg;
            if !is_set_operation(leftmost) || has_own_select_clauses(leftmost) {
                break;
            }
        }

        if (is_set_operation(leftmost) || has_own_select_clauses(leftmost))
            && !self.has_distinct_output_names(leftmost)
        {
            return Err(ParseError::not_supported(
                "a parenthesized leading set operation operand without distinct column names",
            )
            .with_hint("Give the columns of the first operand distinct names with AS."));
        }
        let first_select = self.translate_compound_operand(leftmost)?;
        let compounds = right_operands
            .into_iter()
            .rev()
            .map(|(operator, rarg)| {
                Ok(ast::CompoundSelect {
                    operator,
                    select: self.translate_compound_operand(rarg)?,
                })
            })
            .collect::<Result<Vec<_>, ParseError>>()?;

        let order_by = self.translate_select_order_by(select.sort_clause())?;
        // FIXME(pg-collation): core reads `ORDER BY a COLLATE "C"` of a set operation with
        // SQLite's rule and looks for "C" among the engine's collations. PostgreSQL's
        // transformSetOperationStmt takes only a result column name or number there, so it
        // refuses every COLLATE term with this error. A port of that rule replaces this check.
        let is_collate = |node: Option<NodeRef<'_>>| {
            matches!(node, Some(NodeRef::SortBy(sort_by))
                if matches!(sort_by.node(), Some(NodeRef::CollateClause(_))))
        };
        if select.sort_clause().iter().any(is_collate) {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "invalid UNION/INTERSECT/EXCEPT ORDER BY clause",
            )
            .with_hint(
                "Add the expression/function to every SELECT, or move the UNION into a FROM clause.",
            ));
        }
        let limit = self.translate_select_limit(select)?;
        let with = self.translate_with_clause(select.with_clause())?;

        Ok(ast::Select {
            with,
            body: ast::SelectBody {
                select: first_select,
                compounds,
            },
            order_by,
            limit,
        })
    }

    fn has_distinct_output_names(&self, stmt: View<'_, SelectStmt>) -> bool {
        let mut leaf = stmt;
        while is_set_operation(leaf) {
            let Some(larg) = leaf.larg() else {
                return false;
            };
            leaf = larg;
        }
        if leaf.target_list().is_empty() {
            return !leaf.values_lists().is_empty();
        }
        let mut names = std::collections::HashSet::new();
        for target in leaf.target_list() {
            let Some(NodeRef::ResTarget(res_target)) = target else {
                return false;
            };
            let Some(val) = res_target.val() else {
                return false;
            };
            if let NodeRef::ColumnRef(col_ref) = val {
                if col_ref
                    .fields()
                    .last()
                    .is_some_and(|f| matches!(f, Some(NodeRef::AStar(_))))
                {
                    return false;
                }
            }
            let name = if res_target.name().unwrap_or_default().is_empty() {
                match derived_column_name(Some(val)) {
                    Some(ColumnName::Known(name)) => name,
                    // Only the binding of the query knows this name.
                    Some(ColumnName::OfStarSubquery) => return false,
                    None if matches!(val, NodeRef::AConst(_)) => "?column?".to_string(),
                    None => return false,
                }
            } else {
                res_target.name().unwrap_or_default().to_string()
            };
            if !names.insert(name.clone()) {
                return false;
            }
        }
        true
    }

    fn translate_compound_operand(
        &self,
        stmt: View<'_, SelectStmt>,
    ) -> Result<ast::OneSelect, ParseError> {
        if !is_set_operation(stmt) && !has_own_select_clauses(stmt) {
            return self.translate_one_select(stmt);
        }
        Ok(ast::OneSelect::Select {
            distinctness: None,
            columns: vec![ast::ResultColumn::Star],
            from: Some(ast::FromClause {
                select: Box::new(ast::SelectTable::Select {
                    select: self.translate_select(stmt)?,
                    alias: None,
                    lateral: false,
                    set_operation_input: !is_set_operation(stmt),
                }),
                joins: vec![],
            }),
            where_clause: None,
            group_by: None,
            window_clause: vec![],
        })
    }

    /// Translate a single leaf SELECT (no set operations) into a OneSelect.
    fn translate_one_select(
        &self,
        select: View<'_, SelectStmt>,
    ) -> Result<ast::OneSelect, ParseError> {
        // The first leaf of a compound can carry an IntoClause, which PG
        // treats as CREATE TABLE AS; reject it rather than implement that
        // form. A later leaf is rejected here too, when it is translated.
        if select.into_clause().is_some() {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "SELECT ... INTO is not allowed here",
            ));
        }
        if !select.locking_clause().is_empty() {
            return Err(ParseError::not_supported(
                "SELECT ... FOR UPDATE / FOR SHARE",
            ));
        }

        if is_values(select) {
            return Ok(ast::OneSelect::Values(
                self.translate_values(select.values_lists(), false)?.0,
            ));
        }

        let from_clause = if !select.from_clause().is_empty() {
            Some(self.translate_from_items(select.from_clause())?)
        } else {
            None
        };

        let target_list = select.target_list();
        if target_list.is_empty() {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "SELECT requires at least one column or expression".to_string(),
            ));
        }

        let result_columns = self.translate_target_list(target_list)?;

        let where_clause = if let Some(where_clause) = select.where_clause() {
            Some(self.translate_expr(where_clause)?)
        } else {
            None
        };

        let distinctness = self.translate_distinct_clause(select)?;

        let group_by = self.translate_group_by(select.group_clause(), select.having_clause())?;

        let window_clause = self.translate_window_clause(select.window_clause())?;

        Ok(ast::OneSelect::Select {
            distinctness,
            columns: result_columns,
            from: from_clause,
            where_clause: where_clause.map(Box::new),
            group_by,
            window_clause,
        })
    }

    /// A plain DISTINCT is a list of one empty node; DISTINCT ON is the list of its expressions.
    fn translate_distinct_clause(
        &self,
        select: View<'_, SelectStmt>,
    ) -> Result<Option<ast::SelectDistinctness>, ParseError> {
        let distinct_clause = select.distinct_clause();
        if distinct_clause.is_empty() {
            return Ok(None);
        }
        if distinct_clause.iter().all(|node| node.is_none()) {
            return Ok(Some(ast::SelectDistinctness::Distinct));
        }
        Self::reject_constant_that_is_not_a_position(distinct_clause, "DISTINCT ON")?;
        let exprs = distinct_clause
            .iter()
            .map(|node| self.translate_expr(expression_node(node)?).map(Box::new))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(ast::SelectDistinctness::DistinctOn(exprs)))
    }

    /// Translate multiple FROM items. The first becomes the primary table,
    /// subsequent items become comma-joins (implicit cross join).
    fn translate_from_items(&self, from_items: ListRef<'_>) -> Result<ast::FromClause, ParseError> {
        let mut from_clause = self.translate_from_clause(from_items.first().flatten())?;
        // Additional FROM items are comma-joins (implicit cross join)
        for item in from_items.iter().skip(1) {
            let table = match item {
                Some(NodeRef::RangeVar(range_var)) => self.translate_range_var(range_var)?,
                Some(NodeRef::JoinExpr(join_expr)) => {
                    // A JoinExpr as a comma-separated item — flatten its joins
                    let nested = self.translate_join_expr(join_expr)?;
                    if nested.joins.iter().any(join_keeps_unmatched_right_rows) {
                        return Err(ParseError::sqlstate(
                            ERRCODE_FEATURE_NOT_SUPPORTED,
                            "RIGHT and FULL joins after a comma in FROM are not supported"
                                .to_string(),
                        )
                        .with_hint(
                            "Write a CROSS JOIN (b RIGHT JOIN c ON ...) instead of the comma.",
                        ));
                    }
                    from_clause.joins.push(ast::JoinedSelectTable {
                        operator: ast::JoinOperator::Comma,
                        table: nested.select,
                        constraint: None,
                    });
                    from_clause.joins.extend(nested.joins);
                    continue;
                }
                Some(NodeRef::RangeFunction(range_func)) => {
                    self.translate_range_function(range_func)?
                }
                Some(NodeRef::RangeSubselect(range_sub)) => {
                    self.translate_range_subselect(range_sub)?
                }
                other => return Err(unsupported_from_item(other)),
            };
            from_clause.joins.push(ast::JoinedSelectTable {
                operator: ast::JoinOperator::Comma,
                table: Box::new(table),
                constraint: None,
            });
        }
        Ok(from_clause)
    }

    fn translate_from_clause(
        &self,
        from_item: Option<NodeRef<'_>>,
    ) -> Result<ast::FromClause, ParseError> {
        match from_item {
            Some(NodeRef::RangeVar(range_var)) => {
                let select_table = self.translate_range_var(range_var)?;

                Ok(ast::FromClause {
                    select: Box::new(select_table),
                    joins: vec![],
                })
            }
            Some(NodeRef::JoinExpr(join_expr)) => self.translate_join_expr(join_expr),
            Some(NodeRef::RangeSubselect(range_sub)) => {
                let select_table = self.translate_range_subselect(range_sub)?;
                Ok(ast::FromClause {
                    select: Box::new(select_table),
                    joins: vec![],
                })
            }
            Some(NodeRef::RangeFunction(range_func)) => {
                let select_table = self.translate_range_function(range_func)?;
                Ok(ast::FromClause {
                    select: Box::new(select_table),
                    joins: vec![],
                })
            }
            other => Err(unsupported_from_item(other)),
        }
    }

    fn translate_range_var(
        &self,
        range_var: View<'_, RangeVar>,
    ) -> Result<ast::SelectTable, ParseError> {
        reject_column_aliases(range_var.alias(), "a table")?;
        let mut qualified_name = self.qualified_name_from_range_var(range_var)?;
        // The FROM item carries the alias; a name that carried it too would
        // print it twice in stored SQL.
        qualified_name.alias = None;
        let alias = match range_var.alias() {
            Some(a) => Some(a.aliasname().unwrap_or_default().to_string()),
            None if qualified_name.name.as_str() != range_var.relname().unwrap_or_default() => {
                Some(range_var.relname().unwrap_or_default().to_string())
            }
            None => None,
        }
        .map(|name| ast::As::Elided(exact_name(name)));

        Ok(ast::SelectTable::Table(qualified_name, alias, None))
    }

    fn translate_range_subselect(
        &self,
        range_sub: View<'_, RangeSubselect>,
    ) -> Result<ast::SelectTable, ParseError> {
        let subquery_node = range_sub.subquery().ok_or_else(|| {
            ParseError::internal_error("RangeSubselect missing subquery".to_string())
        })?;
        let select_stmt = match Some(subquery_node) {
            Some(NodeRef::SelectStmt(s)) => s,
            _ => {
                return Err(ParseError::internal_error(
                    "RangeSubselect subquery is not a SelectStmt".to_string(),
                ));
            }
        };
        let mut select = self.translate_select(select_stmt)?;
        if let Some(alias) = range_sub.alias() {
            rename_result_columns(
                &mut select,
                alias.aliasname().unwrap_or_default(),
                alias_column_names(alias)?,
            )?;
        }
        let alias = range_sub
            .alias()
            .map(|a| ast::As::Elided(exact_name(a.aliasname().unwrap_or_default().to_string())));
        Ok(ast::SelectTable::Select {
            select,
            alias,
            lateral: range_sub.lateral(),
            set_operation_input: false,
        })
    }

    /// Translates a function in FROM to a table call. The typer resolves it in pg_proc.
    fn translate_range_function(
        &self,
        range_func: View<'_, RangeFunction>,
    ) -> Result<ast::SelectTable, ParseError> {
        // FIXME(pg-range-function): ROWS FROM with several functions runs them side by side.
        // `ast::SelectTable::TableCall` holds one call.
        let functions: Vec<_> = range_func.functions().iter().collect();
        let &[func_item] = functions.as_slice() else {
            return Err(ParseError::not_supported(
                "ROWS FROM with several functions",
            ));
        };
        // Each item is a list of the call and its column definition list.
        let Some(NodeRef::List(item)) = func_item else {
            return Err(ParseError::internal_error(
                "a function in FROM is not a list",
            ));
        };
        let items: Vec<_> = item.items().iter().collect();
        let &[call, item_definitions] = items.as_slice() else {
            return Err(ParseError::internal_error(
                "a function in FROM is not a call and a column definition list",
            ));
        };
        // PostgreSQL turns a plain `unnest(a, b)` into `unnest(a), unnest(b)` side by side.
        if let Some(NodeRef::FuncCall(func_call)) = call {
            let names: Vec<_> = func_call.funcname().iter().collect();
            let unnest_name = matches!(
                names.as_slice(),
                [Some(NodeRef::String(name))] if name.sval() == "unnest"
            );
            if unnest_name
                && func_call.args().len() > 1
                && !function_call_is_decorated(func_call)
                && item_definitions.is_none()
            {
                if !range_func.coldeflist().is_empty() {
                    return Err(ParseError::syntax_error(
                        "UNNEST() with multiple arguments cannot have a column definition list",
                    )
                    .with_hint(
                        "Use separate UNNEST() calls inside ROWS FROM(), and attach a column definition list to each one.",
                    ));
                }
                // FIXME(pg-range-function): the separate calls run side by side, as in ROWS FROM.
                return Err(ParseError::not_supported("UNNEST() with several arguments"));
            }
        }
        // ROWS FROM puts the column definition list in the item. A plain call puts it in the
        // RangeFunction.
        if !range_func.coldeflist().is_empty() {
            if item_definitions.is_some() {
                return Err(ParseError::syntax_error(
                    "multiple column definition lists are not allowed for the same function",
                ));
            }
            if range_func.ordinality() {
                return Err(ParseError::syntax_error(
                    "WITH ORDINALITY cannot be used with a column definition list",
                ));
            }
        }
        let definitions = match item_definitions {
            Some(NodeRef::List(list)) => list.items(),
            None => range_func.coldeflist(),
            Some(_) => {
                return Err(ParseError::internal_error(
                    "a column definition list is not a list",
                ))
            }
        };
        let definitions = definitions
            .iter()
            .map(|definition| match definition {
                Some(NodeRef::ColumnDef(definition)) => {
                    self.translate_column_definition(definition)
                }
                _ => Err(ParseError::internal_error(
                    "a column definition list has an item that is not a column",
                )),
            })
            .collect::<Result<Vec<_>, _>>()?;
        // CURRENT_DATE, COALESCE(...) and such also land here as one-row functions.
        let Some(NodeRef::FuncCall(func_call)) = call else {
            return Err(ParseError::not_supported(
                "an expression that is not a function call as a function in FROM",
            ));
        };
        if function_call_is_decorated(func_call) {
            return Err(ParseError::not_supported(
                "VARIADIC, *, DISTINCT, ORDER BY, FILTER or OVER on a function in FROM",
            ));
        }
        let args = func_call
            .args()
            .iter()
            .map(|arg| self.translate_expr(expression_node(arg)?).map(Box::new))
            .collect::<Result<_, _>>()?;
        let alias = range_func
            .alias()
            .map(|alias| ast::As::Elided(exact_name(alias.aliasname().unwrap_or_default())));
        let aliases = match range_func.alias() {
            Some(alias) => alias_column_names(alias)?
                .into_iter()
                .map(exact_name)
                .collect(),
            None => Vec::new(),
        };
        let columns = (range_func.ordinality() || !aliases.is_empty() || !definitions.is_empty())
            .then(|| {
                Box::new(ast::TableCallColumns {
                    ordinality: range_func.ordinality(),
                    aliases,
                    definitions,
                })
            });
        // LATERAL changes nothing here: a function in FROM always sees earlier FROM items.
        Ok(ast::SelectTable::TableCall(
            ast::QualifiedName::single(exact_name(function_name(func_call.funcname())?)),
            args,
            alias,
            columns,
        ))
    }

    /// Translates one column of a function's column definition list.
    fn translate_column_definition(
        &self,
        col_def: View<'_, ColumnDef>,
    ) -> Result<ast::ColumnDefinition, ParseError> {
        let type_name = col_def
            .type_name()
            .ok_or_else(|| ParseError::internal_error("column definition missing type"))?;
        if type_name.setof() {
            return Err(ParseError::sqlstate(
                ERRCODE_INVALID_TABLE_DEFINITION,
                format!(
                    "column \"{}\" cannot be declared SETOF",
                    col_def.colname().unwrap_or_default()
                ),
            ));
        }
        Ok(ast::ColumnDefinition {
            col_name: exact_name(col_def.colname().unwrap_or_default()),
            col_type: Some(self.translate_type_name(type_name)?),
            constraints: column_collation(col_def)?.into_iter().collect(),
        })
    }

    fn translate_join_expr(
        &self,
        join_expr: View<'_, JoinExpr>,
    ) -> Result<ast::FromClause, ParseError> {
        // Flatten the left-deep join tree: collect the primary table and all joins
        let mut joins = Vec::new();
        let primary_table = self.flatten_join_tree(join_expr, &mut joins)?;

        Ok(ast::FromClause {
            select: Box::new(primary_table),
            joins,
        })
    }

    fn flatten_join_tree(
        &self,
        join_expr: View<'_, JoinExpr>,
        joins: &mut Vec<ast::JoinedSelectTable>,
    ) -> Result<ast::SelectTable, ParseError> {
        if join_expr.alias().is_some() {
            return Err(
                ParseError::not_supported("an alias on a parenthesized JOIN")
                    .with_hint("Use a subquery: (SELECT ... FROM a JOIN b ...) AS j."),
            );
        }
        if join_expr.join_using_alias().is_some() {
            return Err(ParseError::not_supported("JOIN ... USING (...) AS alias").with_hint("Remove the alias after USING (...) and refer to the USING columns without a table name."));
        }

        // Recursively process the left side
        let primary_table = if let Some(larg) = join_expr.larg() {
            match Some(larg) {
                Some(NodeRef::RangeVar(range_var)) => self.translate_range_var(range_var)?,
                Some(NodeRef::JoinExpr(nested_join)) => {
                    self.flatten_join_tree(nested_join, joins)?
                }
                Some(NodeRef::RangeSubselect(range_sub)) => {
                    self.translate_range_subselect(range_sub)?
                }
                Some(NodeRef::RangeFunction(range_func)) => {
                    self.translate_range_function(range_func)?
                }
                other => return Err(unsupported_from_item(other)),
            }
        } else {
            return Err(ParseError::internal_error(
                "Missing left side of JOIN".to_string(),
            ));
        };

        // Process the right side
        let right_table = if let Some(rarg) = join_expr.rarg() {
            match Some(rarg) {
                Some(NodeRef::RangeVar(range_var)) => self.translate_range_var(range_var)?,
                Some(NodeRef::JoinExpr(nested_join)) => {
                    ast::SelectTable::Sub(self.translate_join_expr(nested_join)?, None)
                }
                Some(NodeRef::RangeSubselect(range_sub)) => {
                    self.translate_range_subselect(range_sub)?
                }
                Some(NodeRef::RangeFunction(range_func)) => {
                    self.translate_range_function(range_func)?
                }
                other => return Err(unsupported_from_item(other)),
            }
        } else {
            return Err(ParseError::internal_error(
                "Missing right side of JOIN".to_string(),
            ));
        };

        // Map pg_query JoinType to Turso JoinOperator
        let pg_jt = join_expr.jointype();
        let mut jt = match pg_jt {
            PgJoinType::JoinInner => ast::JoinType::INNER,
            PgJoinType::JoinLeft => ast::JoinType::LEFT | ast::JoinType::OUTER,
            PgJoinType::JoinRight => ast::JoinType::RIGHT | ast::JoinType::OUTER,
            PgJoinType::JoinFull => {
                ast::JoinType::LEFT | ast::JoinType::RIGHT | ast::JoinType::OUTER
            }
            other => unreachable!("the grammar gives no join of the kind {other:?}"),
        };
        if join_expr.is_natural() {
            jt |= ast::JoinType::NATURAL;
        }
        let operator = ast::JoinOperator::TypedJoin(if jt.is_empty() { None } else { Some(jt) });

        // Translate join constraint (ON / USING)
        let constraint = if let Some(quals) = join_expr.quals() {
            Some(ast::JoinConstraint::On(Box::new(
                self.translate_expr(quals)?,
            )))
        } else if !join_expr.using_clause().is_empty() {
            let names = extract_key_columns(join_expr.using_clause())?
                .into_iter()
                .map(exact_name)
                .collect();
            Some(ast::JoinConstraint::Using(names))
        } else {
            None
        };

        joins.push(ast::JoinedSelectTable {
            operator,
            table: Box::new(right_table),
            constraint,
        });

        Ok(primary_table)
    }

    fn translate_target_list<'a>(
        &self,
        target_list: impl IntoIterator<Item = Option<NodeRef<'a>>>,
    ) -> Result<Vec<ast::ResultColumn>, ParseError> {
        let mut result_columns = Vec::new();

        for target in target_list {
            match target {
                Some(NodeRef::ResTarget(res_target)) => {
                    if let Some(val) = res_target.val() {
                        // Check if this is a SELECT *
                        if let NodeRef::AStar(_) = val {
                            result_columns.push(ast::ResultColumn::Star);
                        } else if let NodeRef::ColumnRef(col_ref) = val {
                            // Check if this is a star reference (* or table.*)
                            if let Some(Some(NodeRef::AStar(_))) = col_ref.fields().last() {
                                if col_ref.fields().len() == 1 {
                                    // SELECT *
                                    result_columns.push(ast::ResultColumn::Star);
                                } else {
                                    let fields: Vec<_> = col_ref.fields().iter().collect();
                                    let [table, _] = fields.as_slice() else {
                                        return Err(ParseError::not_supported(
                                            "schema.table.* in a select list",
                                        )
                                        .with_hint("Write table.* without the schema."));
                                    };
                                    let Some(NodeRef::String(s)) = table else {
                                        return Err(ParseError::internal_error(
                                            "invalid table.* reference",
                                        ));
                                    };
                                    result_columns
                                        .push(ast::ResultColumn::TableStar(exact_name(s.sval())));
                                }
                                continue;
                            }
                            // Regular column reference
                            let expr = self.translate_expr(val)?;
                            let alias: Option<ast::As> =
                                if res_target.name().unwrap_or_default().is_empty() {
                                    None
                                } else {
                                    Some(ast::As::Elided(exact_name(
                                        res_target.name().unwrap_or_default(),
                                    )))
                                };
                            result_columns.push(ast::ResultColumn::Expr(Box::new(expr), alias));
                        } else {
                            let expr = self.translate_expr(val)?;
                            let alias: Option<ast::As> =
                                if res_target.name().unwrap_or_default().is_empty() {
                                    match derived_column_name(Some(val)) {
                                        Some(ColumnName::Known(name)) => {
                                            Some(ast::As::Elided(exact_name(name)))
                                        }
                                        // The binding of the query names the column.
                                        Some(ColumnName::OfStarSubquery) => None,
                                        None => Some(ast::As::ImplicitColumnName(exact_name(
                                            "?column?",
                                        ))),
                                    }
                                } else {
                                    Some(ast::As::Elided(exact_name(
                                        res_target.name().unwrap_or_default(),
                                    )))
                                };
                            result_columns.push(ast::ResultColumn::Expr(Box::new(expr), alias));
                        }
                    }
                }
                _ => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        "Unsupported target list item".to_string(),
                    ));
                }
            }
        }

        Ok(result_columns)
    }

    pub(crate) fn translate_expr(&self, node: NodeRef<'_>) -> Result<ast::Expr, ParseError> {
        match node {
            NodeRef::ColumnRef(col_ref) => self.translate_column_ref(col_ref),
            NodeRef::AConst(a_const) => self.translate_const(a_const),
            NodeRef::AExpr(a_expr) => self.translate_a_expr(a_expr),
            NodeRef::BoolExpr(bool_expr) => self.translate_bool_expr(bool_expr),
            NodeRef::FuncCall(func_call) => self.translate_func_call(func_call),
            NodeRef::CaseExpr(case_expr) => self.translate_case_expr(case_expr),
            NodeRef::CollateClause(collate) => self.translate_collate_clause(collate),
            NodeRef::TypeCast(type_cast) => self.translate_type_cast(type_cast),
            NodeRef::SubLink(sub_link) => self.translate_sublink(sub_link),
            NodeRef::RowExpr(row) => self.translate_row_expr(row),
            NodeRef::NullTest(null_test) => self.translate_null_test(null_test),
            NodeRef::ParamRef(param_ref) => self.translate_param_ref(param_ref),
            NodeRef::BooleanTest(bt) => self.translate_boolean_test(bt),
            NodeRef::CoalesceExpr(coalesce) => self.translate_coalesce(coalesce),
            NodeRef::MinMaxExpr(minmax) => self.translate_min_max(minmax),
            NodeRef::SqlvalueFunction(svf) => self.translate_sql_value_function(svf),
            NodeRef::SetToDefault(_) => {
                // DEFAULT in a VALUES row — core's resolve_defaults_in_row()
                // replaces Expr::Default with the column's schema default.
                Ok(ast::Expr::Default)
            }
            NodeRef::AArrayExpr(array_expr) => self.translate_array_expr(array_expr),
            NodeRef::AIndirection(indirection) => self.translate_indirection(indirection),
            NodeRef::NamedArgExpr(_) => Err(ParseError::not_supported(
                "a named argument in a function call",
            )),
            NodeRef::AStar(_) => {
                // SELECT * - this should be handled as ResultColumn::Star in translate_target_list
                Err(ParseError::internal_error(
                    "AStar should not be translated as expression".to_string(),
                ))
            }
            NodeRef::JsonParseExpr(_) => Err(ParseError::not_supported("JSON()")),
            NodeRef::JsonScalarExpr(_) => Err(ParseError::not_supported("JSON_SCALAR()")),
            NodeRef::JsonSerializeExpr(_) => Err(ParseError::not_supported("JSON_SERIALIZE()")),
            NodeRef::JsonObjectConstructor(_) => Err(ParseError::not_supported("JSON_OBJECT()")),
            NodeRef::JsonArrayConstructor(_) | NodeRef::JsonArrayQueryConstructor(_) => {
                Err(ParseError::not_supported("JSON_ARRAY()"))
            }
            NodeRef::JsonObjectAgg(_) => Err(ParseError::not_supported("JSON_OBJECTAGG()")),
            NodeRef::JsonArrayAgg(_) => Err(ParseError::not_supported("JSON_ARRAYAGG()")),
            // FIXME(pg-grouping-sets): ROLLUP, CUBE and GROUPING SETS group a row several times.
            // Core groups by one key list. A plan with several groupings replaces this.
            NodeRef::GroupingSet(grouping_set) => {
                Err(ParseError::not_supported(match grouping_set.kind() {
                    pg_ast::GroupingSetKind::GroupingSetRollup => "ROLLUP",
                    pg_ast::GroupingSetKind::GroupingSetCube => "CUBE",
                    _ => "GROUPING SETS",
                }))
            }
            NodeRef::GroupingFunc(_) => Err(ParseError::not_supported("GROUPING()")),
            // FIXME(pg-xml): tursopg has no xml type and no xml functions.
            NodeRef::XmlExpr(_) | NodeRef::XmlSerialize(_) => {
                Err(ParseError::not_supported("an XML function"))
            }
            NodeRef::JsonIsPredicate(_) => Err(ParseError::not_supported("IS JSON")),
            NodeRef::JsonFuncExpr(_) => Err(ParseError::not_supported(
                "JSON_EXISTS(), JSON_QUERY() and JSON_VALUE()",
            )),
            NodeRef::MergeSupportFunc(_) => Err(ParseError::not_supported("MERGE_ACTION()")),
            // FIXME(pg-parse-nodes): other expression nodes are not translated. Each gets an arm
            // when a test needs it.
            other => Err(ParseError::not_supported(format!(
                "an expression of the kind {}",
                parse_node_name(Some(other))
            ))),
        }
    }

    /// Translates a column reference.
    #[inline(never)]
    fn translate_column_ref(&self, col_ref: View<'_, ColumnRef>) -> Result<ast::Expr, ParseError> {
        let fields = col_ref.fields();
        let star = matches!(fields.last(), Some(Some(NodeRef::AStar(_))));
        let names = if star {
            // The names before the `*`, read as extract_key_columns reads a
            // list of names: it takes a whole list, not a part of one.
            fields
                .iter()
                .take(fields.len() - 1)
                .map(|field| match field {
                    Some(NodeRef::String(name)) => Ok(name.sval().to_string()),
                    _ => Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        "expected a name",
                    )),
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            extract_key_columns(fields)?
        };
        if star {
            return match names.as_slice() {
                [] => Err(ParseError::internal_error(
                    "* is not an expression".to_string(),
                )),
                // `t.*` in an expression is the whole row of `t`.
                // The AST writes it as `Qualified(t, "*")`.
                [table] => Ok(ast::Expr::Qualified(
                    exact_name(table.clone()),
                    exact_name("*"),
                )),
                _ => Err(ParseError::not_supported("schema.table.* in an expression")),
            };
        }
        match names.as_slice() {
            [] => Err(ParseError::internal_error(
                "Empty column reference".to_string(),
            )),
            [column] => Ok(ast::Expr::Id(exact_name(column.clone()))),
            [table, column] => Ok(ast::Expr::Qualified(
                exact_name(table.clone()),
                exact_name(column.clone()),
            )),
            // schema.table.column. The table name is not mapped: FROM aliases
            // a renamed table with its original name.
            [schema, table, column] => Ok(ast::Expr::DoublyQualified(
                exact_name(schema_qualifier(schema)?),
                exact_name(table.clone()),
                exact_name(column.clone()),
            )),
            _ => Err(ParseError::not_supported("a cross-database reference")),
        }
    }

    /// Translates a COLLATE clause. The typer looks up the collation name.
    #[inline(never)]
    fn translate_collate_clause(
        &self,
        collate: View<'_, CollateClause>,
    ) -> Result<ast::Expr, ParseError> {
        let arg = collate.arg().ok_or_else(|| {
            ParseError::internal_error("COLLATE clause missing inner expression".to_string())
        })?;
        Ok(ast::Expr::Collate(
            Box::new(self.translate_operand(arg)?),
            collation_name(collate.collname())?,
        ))
    }

    /// Translates a type cast: `CAST(x AS t)`, `x::t` or `t 'literal'`.
    #[inline(never)]
    fn translate_type_cast(&self, type_cast: View<'_, TypeCast>) -> Result<ast::Expr, ParseError> {
        let arg = type_cast
            .arg()
            .ok_or_else(|| ParseError::internal_error("TypeCast missing arg".to_string()))?;
        let type_name = type_cast
            .type_name()
            .ok_or_else(|| ParseError::internal_error("TypeCast missing type_name".to_string()))?;
        Ok(ast::Expr::Cast {
            expr: Box::new(self.translate_expr(arg)?),
            type_name: Some(self.translate_type_name(type_name)?),
        })
    }

    /// Translates a row constructor: `ROW(a, b)` or `(a, b)`.
    #[inline(never)]
    fn translate_row_expr(&self, row: View<'_, RowExpr>) -> Result<ast::Expr, ParseError> {
        let values = row
            .args()
            .iter()
            .map(|arg| {
                refuse_star_to_expand(arg, "a row constructor")?;
                self.translate_expr(expression_node(arg)?)
            })
            .collect::<Result<_, _>>()?;
        Ok(unresolved(ast::Unresolved::Row(values)))
    }

    /// Translates an IS [NOT] NULL test.
    #[inline(never)]
    fn translate_null_test(&self, null_test: View<'_, NullTest>) -> Result<ast::Expr, ParseError> {
        use pg_ast::NullTestType;
        let arg = null_test
            .arg()
            .ok_or_else(|| ParseError::internal_error("NullTest missing arg".to_string()))?;
        let arg = Box::new(self.translate_operand(arg)?);
        match null_test.nulltesttype() {
            NullTestType::IsNull => Ok(ast::Expr::IsNull(arg)),
            NullTestType::IsNotNull => Ok(ast::Expr::NotNull(arg)),
        }
    }

    /// Translates a parameter reference such as $1.
    #[inline(never)]
    fn translate_param_ref(&self, param_ref: View<'_, ParamRef>) -> Result<ast::Expr, ParseError> {
        let index = u32::try_from(param_ref.number())
            .ok()
            .and_then(std::num::NonZeroU32::new)
            .ok_or_else(|| {
                ParseError::sqlstate(
                    ERRCODE_UNDEFINED_PARAMETER,
                    format!("there is no parameter ${}", param_ref.number()),
                )
            })?;
        let parameter = match self.parameter_types.get(index.get() as usize - 1) {
            Some(ty) => ast::Parameter {
                index,
                kind: ast::ParameterKind::Declared(Box::new(ty.clone())),
            },
            None => ast::Parameter::numbered(index),
        };
        Ok(ast::Expr::Parameter(parameter))
    }

    /// Translates an IS [NOT] TRUE, FALSE or UNKNOWN test.
    #[inline(never)]
    fn translate_boolean_test(&self, bt: View<'_, BooleanTest>) -> Result<ast::Expr, ParseError> {
        use pg_ast::BoolTestType;
        let arg = bt
            .arg()
            .ok_or_else(|| ParseError::internal_error("BooleanTest missing arg"))?;
        let test = match bt.booltesttype() {
            BoolTestType::IsTrue => ast::BooleanTest::IsTrue,
            BoolTestType::IsNotTrue => ast::BooleanTest::IsNotTrue,
            BoolTestType::IsFalse => ast::BooleanTest::IsFalse,
            BoolTestType::IsNotFalse => ast::BooleanTest::IsNotFalse,
            BoolTestType::IsUnknown => ast::BooleanTest::IsUnknown,
            BoolTestType::IsNotUnknown => ast::BooleanTest::IsNotUnknown,
        };
        Ok(unresolved(ast::Unresolved::BooleanTest {
            arg: self.translate_operand(arg)?,
            test,
        }))
    }

    /// Translates a COALESCE expression.
    #[inline(never)]
    fn translate_coalesce(
        &self,
        coalesce: View<'_, CoalesceExpr>,
    ) -> Result<ast::Expr, ParseError> {
        Ok(unresolved(ast::Unresolved::Coalesce(
            self.translate_exprs(coalesce.args())?,
        )))
    }

    /// Translates a GREATEST or LEAST expression.
    #[inline(never)]
    fn translate_min_max(&self, minmax: View<'_, MinMaxExpr>) -> Result<ast::Expr, ParseError> {
        use pg_ast::MinMaxOp;
        let greatest = match minmax.op() {
            MinMaxOp::IsGreatest => true,
            MinMaxOp::IsLeast => false,
        };
        Ok(unresolved(ast::Unresolved::MinMax {
            greatest,
            args: self.translate_exprs(minmax.args())?,
        }))
    }

    fn translate_exprs(&self, nodes: ListRef<'_>) -> Result<Vec<ast::Expr>, ParseError> {
        nodes
            .iter()
            .map(|node| self.translate_expr(expression_node(node)?))
            .collect()
    }

    /// Translates a function written without parentheses, such as CURRENT_DATE.
    /// The precision of `CURRENT_TIME(n)` comes as `typmod`.
    #[inline(never)]
    fn translate_sql_value_function(
        &self,
        svf: View<'_, SqlValueFunction>,
    ) -> Result<ast::Expr, ParseError> {
        use ast::SqlValueFunction as Function;
        use pg_ast::SqlValueFunctionOp as Op;
        let (function, has_precision) = match svf.op() {
            Op::SvfopCurrentDate => (Function::CurrentDate, false),
            Op::SvfopCurrentTime => (Function::CurrentTime, false),
            Op::SvfopCurrentTimeN => (Function::CurrentTime, true),
            Op::SvfopCurrentTimestamp => (Function::CurrentTimestamp, false),
            Op::SvfopCurrentTimestampN => (Function::CurrentTimestamp, true),
            Op::SvfopLocaltime => (Function::LocalTime, false),
            Op::SvfopLocaltimeN => (Function::LocalTime, true),
            Op::SvfopLocaltimestamp => (Function::LocalTimestamp, false),
            Op::SvfopLocaltimestampN => (Function::LocalTimestamp, true),
            Op::SvfopCurrentRole => (Function::CurrentRole, false),
            Op::SvfopCurrentUser => (Function::CurrentUser, false),
            Op::SvfopUser => (Function::User, false),
            Op::SvfopSessionUser => (Function::SessionUser, false),
            Op::SvfopCurrentCatalog => (Function::CurrentCatalog, false),
            Op::SvfopCurrentSchema => (Function::CurrentSchema, false),
        };
        Ok(unresolved(ast::Unresolved::SqlValueFunction {
            function,
            precision: has_precision.then_some(svf.typmod()),
        }))
    }

    /// Translates `ARRAY[a, b]`. In `ARRAY[[1, 2], [3, 4]]` each inner array is an element.
    #[inline(never)]
    fn translate_array_expr(
        &self,
        array_expr: View<'_, AArrayExpr>,
    ) -> Result<ast::Expr, ParseError> {
        let elements = array_expr
            .elements()
            .iter()
            .map(|element| self.translate_expr(expression_node(element)?))
            .collect::<Result<_, _>>()?;
        Ok(unresolved(ast::Unresolved::Array(elements)))
    }

    /// Translates subscripts, slices and fields: `a[1]`, `a[1:2]`, `a[1][2]`, `(t).a[1]`.
    #[inline(never)]
    fn translate_indirection(
        &self,
        indirection: View<'_, AIndirection>,
    ) -> Result<ast::Expr, ParseError> {
        let arg = indirection
            .arg()
            .ok_or_else(|| ParseError::internal_error("AIndirection missing arg"))?;
        let mut expr = self.translate_operand(arg)?;
        // Adjacent subscripts form one multi-dimensional subscript node. In `(a[1:2])[3]` the
        // parentheses make a separate node.
        let mut indices = Vec::new();
        let bound =
            |bound: Option<NodeRef<'_>>| bound.map(|bound| self.translate_expr(bound)).transpose();
        for step in indirection.indirection() {
            match step {
                Some(NodeRef::AIndices(item)) => indices.push(ast::SubscriptIndex {
                    lower: bound(item.lidx())?,
                    upper: bound(item.uidx())?,
                    slice: item.is_slice(),
                }),
                Some(NodeRef::String(field)) => {
                    // FIXME(pg-field-select): PostgreSQL finds the system columns of a table
                    // too: `(t).ctid`. The engine has none of them.
                    if is_system_column(field.sval()) {
                        return Err(ParseError::not_supported(format!(
                            "the selection of the field {} of a row",
                            field.sval()
                        )));
                    }
                    expr = unresolved(ast::Unresolved::FieldSelect {
                        base: subscripted(expr, std::mem::take(&mut indices)),
                        field: field.sval().to_string(),
                    });
                }
                Some(NodeRef::AStar(_)) => {
                    return Err(ParseError::not_supported(
                        "the expansion of a composite value with .*",
                    ))
                }
                other => {
                    return Err(ParseError::internal_error(format!(
                        "unexpected indirection {other:?}"
                    )))
                }
            }
        }
        Ok(subscripted(expr, indices))
    }

    /// Translates a constant. A number keeps the scanner's text, so the typer types it as
    /// PostgreSQL does. A string has no type yet.
    fn translate_const(&self, a_const: View<'_, AConst>) -> Result<ast::Expr, ParseError> {
        use pg_ast::view::a_const::Val;

        if a_const.isnull() {
            return Ok(ast::Expr::Literal(ast::Literal::Null));
        }
        let val = a_const
            .val()
            .ok_or_else(|| ParseError::internal_error("Empty constant value".to_string()))?;
        Ok(match val {
            // An integer that fits in 32 bits, also when written as `0x1F`, `0o17` or `1_000`.
            Val::Ival(integer) => ast::Expr::Literal(ast::Literal::Numeric(integer.to_string())),
            // Other numbers keep their text: `1.5`, `1e3`, `99999999999999999999`, `0xFFFFFFFFFF`.
            Val::Fval(float) => ast::Expr::Literal(ast::Literal::Numeric(float.to_string())),
            // The AST writes a string constant in quotes.
            Val::Sval(string) => ast::Expr::Literal(ast::Literal::String(format!(
                "'{}'",
                string.replace('\'', "''")
            ))),
            // `B'0101'` is `b0101` and `X'1F'` is `x1F`.
            Val::Bsval(bit_string) => {
                unresolved(ast::Unresolved::BitString(bit_string.to_string()))
            }
            Val::Boolval(boolean) if boolean => ast::Expr::Literal(ast::Literal::True),
            Val::Boolval(_) => ast::Expr::Literal(ast::Literal::False),
        })
    }

    /// Translates an A_Expr. An operator keeps its name for the typer to resolve.
    fn translate_a_expr(&self, a_expr: View<'_, AExpr>) -> Result<ast::Expr, ParseError> {
        use pg_ast::AExprKind;

        let operand = |operand: Option<NodeRef<'_>>| {
            let operand = operand
                .ok_or_else(|| ParseError::internal_error("an operator without an operand"))?;
            self.translate_operand(operand)
        };
        // No parentheses for an argument that SQL puts in brackets: `x = ANY (b)`, `NULLIF(a, b)`.
        let argument = |argument: Option<NodeRef<'_>>| {
            let argument = argument
                .ok_or_else(|| ParseError::internal_error("an operator without an operand"))?;
            self.translate_expr(argument)
        };
        match a_expr.kind() {
            // LIKE, ILIKE and SIMILAR TO are the operators `~~`, `~~*` and `~` (`!~~` and so on
            // after NOT). With SIMILAR TO or ESCAPE, the right side is an escape function call.
            AExprKind::AexprOp
            | AExprKind::AexprLike
            | AExprKind::AexprIlike
            | AExprKind::AexprSimilar => Ok(unresolved(ast::Unresolved::Operator {
                name: operator_name(a_expr.name())?,
                // A prefix operator has no left operand.
                left: a_expr
                    .lexpr()
                    .map(|left| self.translate_operand(left))
                    .transpose()?,
                right: operand(a_expr.rexpr())?,
            })),
            AExprKind::AexprOpAny | AExprKind::AexprOpAll => {
                Ok(unresolved(ast::Unresolved::Quantified {
                    name: operator_name(a_expr.name())?,
                    all: a_expr.kind() == AExprKind::AexprOpAll,
                    left: operand(a_expr.lexpr())?,
                    right: argument(a_expr.rexpr())?,
                }))
            }
            // The grammar names the operator `=` for each of the next three.
            AExprKind::AexprDistinct => Ok(ast::Expr::Binary(
                Box::new(operand(a_expr.lexpr())?),
                ast::Operator::IsNot,
                Box::new(operand(a_expr.rexpr())?),
            )),
            AExprKind::AexprNotDistinct => Ok(ast::Expr::Binary(
                Box::new(operand(a_expr.lexpr())?),
                ast::Operator::Is,
                Box::new(operand(a_expr.rexpr())?),
            )),
            AExprKind::AexprNullif => Ok(unresolved(ast::Unresolved::NullIf {
                left: argument(a_expr.lexpr())?,
                right: argument(a_expr.rexpr())?,
            })),
            AExprKind::AexprIn => self.translate_in_expr(a_expr),
            AExprKind::AexprBetween => self.translate_between_expr(a_expr, false, false),
            AExprKind::AexprNotBetween => self.translate_between_expr(a_expr, true, false),
            AExprKind::AexprBetweenSym => self.translate_between_expr(a_expr, false, true),
            AExprKind::AexprNotBetweenSym => self.translate_between_expr(a_expr, true, true),
        }
    }

    /// Translates `x [NOT] IN (a, b)`. The grammar names the operator `=` or `<>`.
    fn translate_in_expr(&self, a_expr: View<'_, AExpr>) -> Result<ast::Expr, ParseError> {
        let lhs = a_expr
            .lexpr()
            .ok_or_else(|| ParseError::internal_error("Missing left expression for IN operator"))?;
        let Some(NodeRef::List(list)) = a_expr.rexpr() else {
            return Err(ParseError::internal_error(
                "Expected list for IN operator right side".to_string(),
            ));
        };
        let not = match operator_name(a_expr.name())? {
            ast::OperatorName { schema: None, name } if name == "=" => false,
            ast::OperatorName { schema: None, name } if name == "<>" => true,
            name => {
                return Err(ParseError::internal_error(format!(
                    "unexpected operator {name:?} for IN"
                )))
            }
        };
        Ok(ast::Expr::InList {
            lhs: Box::new(self.translate_operand(lhs)?),
            not,
            rhs: list
                .items()
                .iter()
                .map(|item| self.translate_expr(expression_node(item)?).map(Box::new))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Translates `x [NOT] BETWEEN [SYMMETRIC] a AND b`.
    fn translate_between_expr(
        &self,
        a_expr: View<'_, AExpr>,
        not: bool,
        symmetric: bool,
    ) -> Result<ast::Expr, ParseError> {
        let lhs = a_expr
            .lexpr()
            .ok_or_else(|| ParseError::internal_error("BETWEEN: missing lhs"))?;
        let Some(NodeRef::List(list)) = a_expr.rexpr() else {
            return Err(ParseError::internal_error("BETWEEN: missing bounds"));
        };
        let bounds: Vec<_> = list.items().iter().collect();
        let &[start, end] = bounds.as_slice() else {
            return Err(ParseError::internal_error("BETWEEN: expected two bounds"));
        };
        let lhs = self.translate_operand(lhs)?;
        let start = self.translate_operand(expression_node(start)?)?;
        let end = self.translate_operand(expression_node(end)?)?;
        Ok(if symmetric {
            unresolved(ast::Unresolved::BetweenSymmetric {
                lhs,
                not,
                start,
                end,
            })
        } else {
            ast::Expr::Between {
                lhs: Box::new(lhs),
                not,
                start: Box::new(start),
                end: Box::new(end),
            }
        })
    }

    /// Translates the body of an SQL function that is one SELECT of one expression.
    /// Example: the body `SELECT $1 + 1` becomes `$1 + 1`.
    pub fn translate_function_body(&self, source: &str) -> Result<ast::Expr, ParseError> {
        let (tree, value) = selected_value(source)?;
        self.translate_expr(built_node(&tree, value)?)
    }

    /// Translates the body of an SQL function that is one SELECT that reads tables, to a scalar
    /// subquery: the first column of the first row, or NULL when there is no row.
    pub fn translate_function_query(&self, source: &str) -> Result<ast::Expr, ParseError> {
        use pg_ast::SetOperation;

        // Workaround: LIMIT 1 on a subquery matches PostgreSQL only for a plain one-column SELECT.
        // FIXME(pg-fmgr-sql): an executor of SQL function bodies replaces this.
        let unsupported = || {
            ParseError::not_supported("a function body that is not one plain SELECT of one column")
        };
        let parse_result = crate::parse(source)?;
        let statements: Vec<_> = parse_result.statements().collect();
        let [statement] = statements.as_slice() else {
            return Err(unsupported());
        };
        let Some(NodeRef::SelectStmt(select)) = statement.stmt() else {
            return Err(unsupported());
        };
        let has_other_clauses = !select.values_lists().is_empty()
            || select.limit_count().is_some()
            || select.limit_offset().is_some()
            || !select.locking_clause().is_empty()
            || select.with_clause().is_some()
            || select.into_clause().is_some()
            || select.op() != SetOperation::SetopNone;
        if has_other_clauses {
            return Err(unsupported());
        }
        let targets: Vec<_> = select.target_list().iter().collect();
        let &[target] = targets.as_slice() else {
            return Err(unsupported());
        };
        let Some(NodeRef::ResTarget(target)) = target else {
            return Err(unsupported());
        };
        let ends_in_star =
            |nodes: ListRef<'_>| matches!(nodes.last(), Some(Some(NodeRef::AStar(_))));
        let is_star = match target.val() {
            Some(NodeRef::AStar(_)) => true,
            Some(NodeRef::ColumnRef(column)) => ends_in_star(column.fields()),
            Some(NodeRef::AIndirection(indirection)) => ends_in_star(indirection.indirection()),
            _ => false,
        };
        if is_star {
            return Err(unsupported());
        }
        let mut select = self.translate_select(select)?;
        select.limit = Some(ast::Limit {
            expr: Box::new(ast::Expr::Literal(ast::Literal::Numeric("1".to_string()))),
            offset: None,
        });
        Ok(ast::Expr::Subquery(Box::new(select)))
    }

    /// Translates a stored policy condition to the expression that core applies.
    /// Example: `x IN (SELECT v)` becomes `x = (SELECT v)`.
    pub fn translate_policy_condition(&self, sql: &str) -> Result<ast::Expr, ParseError> {
        let (mut tree, condition) = selected_value(&format!("SELECT {sql}"))?;
        let condition = crate::policy_condition::applied_condition(&mut tree, condition)?;
        self.translate_expr(built_node(&tree, condition)?)
    }

    /// Translates a function call. The typer resolves the name in pg_proc.
    fn translate_func_call(&self, func_call: View<'_, FuncCall>) -> Result<ast::Expr, ParseError> {
        let name = exact_name(function_name(func_call.funcname())?);
        if func_call.func_variadic() {
            // FIXME(pg-variadic): `ast::Expr::FunctionCall` has no place for `f(VARIADIC arr)`.
            return Err(ParseError::not_supported("a VARIADIC function argument"));
        }
        let filter_over = ast::FunctionTail {
            filter_clause: func_call
                .agg_filter()
                .map(|filter| self.translate_expr(filter).map(Box::new))
                .transpose()?,
            over_clause: func_call
                .over()
                .map(|window| self.translate_window_def(window).map(Box::new))
                .transpose()?,
        };
        // With WITHIN GROUP, `f(*)` is `f()`: `mode(*) WITHIN GROUP (ORDER BY x)` runs, and
        // `count(*) WITHIN GROUP (ORDER BY x)` fails with 42809.
        if func_call.agg_star() && !func_call.agg_within_group() {
            return Ok(ast::Expr::FunctionCallStar {
                name,
                filter_over,
                schema_expr: Default::default(),
            });
        }
        let args = func_call
            .args()
            .iter()
            .map(|arg| self.translate_expr(expression_node(arg)?).map(Box::new))
            .collect::<Result<_, _>>()?;
        let order = self.translate_order_by(func_call.agg_order())?;
        let (order_by, within_group) = if func_call.agg_within_group() {
            (vec![], order)
        } else {
            (order, vec![])
        };
        let call = ast::Expr::FunctionCall {
            name,
            distinctness: func_call
                .agg_distinct()
                .then_some(ast::Distinctness::Distinct),
            args,
            order_by,
            within_group,
            filter_over,
            schema_expr: Default::default(),
        };
        // Stored expressions print such a call in SQL syntax again: `EXTRACT(year FROM d)`.
        if func_call.funcformat() == pg_ast::CoercionForm::CoerceSqlSyntax {
            return Ok(unresolved(ast::Unresolved::SqlSyntaxCall(call)));
        }
        Ok(call)
    }

    /// Translate the WINDOW clause (named window definitions) from a SELECT statement.
    fn translate_window_clause(
        &self,
        window_clause: ListRef<'_>,
    ) -> Result<Vec<ast::WindowDef>, ParseError> {
        window_clause
            .iter()
            .map(|node| {
                let wd = match node {
                    Some(NodeRef::WindowDef(wd)) => wd,
                    _ => {
                        return Err(ParseError::internal_error(
                            "WINDOW clause: expected WindowDef node",
                        ));
                    }
                };
                let window = self.translate_window_spec(wd)?;
                Ok(ast::WindowDef {
                    name: exact_name(wd.name().unwrap_or_default()),
                    window,
                })
            })
            .collect()
    }

    /// Translate a WindowDef used as an OVER clause on a function call.
    /// If the WindowDef is just a reference to a named window (OVER w),
    /// returns Over::Name. Otherwise returns Over::Window with the full spec.
    fn translate_window_def(
        &self,
        window_def: View<'_, WindowDef>,
    ) -> Result<ast::Over, ParseError> {
        // When pg_query parses `OVER window_name`, the WindowDef has:
        // - name = "window_name" (the referenced name)
        // - partition_clause = []
        // - order_clause = []
        // If name is set and there's no inline spec, it's a reference.
        if !window_def.name().unwrap_or_default().is_empty()
            && window_def.partition_clause().is_empty()
            && window_def.order_clause().is_empty()
        {
            return Ok(ast::Over::Name(exact_name(
                window_def.name().unwrap_or_default(),
            )));
        }

        let window = self.translate_window_spec(window_def)?;
        Ok(ast::Over::Window(window))
    }

    /// Translate a WindowDef protobuf into an ast::Window (shared by both
    /// WINDOW clause definitions and inline OVER specifications).
    fn translate_window_spec(
        &self,
        window_def: View<'_, WindowDef>,
    ) -> Result<ast::Window, ParseError> {
        // Base window reference (for window inheritance)
        let base = if !window_def.refname().unwrap_or_default().is_empty() {
            Some(exact_name(window_def.refname().unwrap_or_default()))
        } else {
            None
        };

        // PARTITION BY
        let partition_by: Vec<Box<ast::Expr>> = window_def
            .partition_clause()
            .iter()
            .map(|node| Ok(Box::new(self.translate_expr(expression_node(node)?)?)))
            .collect::<Result<Vec<_>, ParseError>>()?;

        // ORDER BY
        let order_by = self.translate_order_by(window_def.order_clause())?;

        // Frame clause from frame_options bitmask
        let frame_clause = self.translate_frame_options(
            window_def.frame_options(),
            window_def.start_offset(),
            window_def.end_offset(),
        )?;

        Ok(ast::Window {
            base,
            partition_by,
            order_by,
            frame_clause,
        })
    }

    fn translate_frame_options(
        &self,
        frame_options: i32,
        start_offset: Option<NodeRef<'_>>,
        end_offset: Option<NodeRef<'_>>,
    ) -> Result<Option<ast::FrameClause>, ParseError> {
        const NONDEFAULT: i32 = 0x00001;
        // RANGE = 0x00002 is the default mode (else branch)
        const ROWS: i32 = 0x00004;
        const GROUPS: i32 = 0x00008;
        const BETWEEN: i32 = 0x00010;
        const START_UNBOUNDED_PRECEDING: i32 = 0x00020;
        const END_UNBOUNDED_FOLLOWING: i32 = 0x00100;
        const START_CURRENT_ROW: i32 = 0x00200;
        const END_CURRENT_ROW: i32 = 0x00400;
        const START_OFFSET_PRECEDING: i32 = 0x00800;
        const END_OFFSET_PRECEDING: i32 = 0x01000;
        const START_OFFSET_FOLLOWING: i32 = 0x02000;
        const END_OFFSET_FOLLOWING: i32 = 0x04000;
        const EXCLUDE_CURRENT_ROW: i32 = 0x08000;
        const EXCLUDE_GROUP: i32 = 0x10000;
        const EXCLUDE_TIES: i32 = 0x20000;

        // If not explicitly specified, use default (no frame clause in AST)
        if frame_options & NONDEFAULT == 0 {
            return Ok(None);
        }

        let mode = if frame_options & ROWS != 0 {
            ast::FrameMode::Rows
        } else if frame_options & GROUPS != 0 {
            ast::FrameMode::Groups
        } else {
            ast::FrameMode::Range
        };

        // The grammar stores the offset of a bound as an expression: the `2` of `2 PRECEDING`.
        let offset = |node: Option<NodeRef<'_>>| {
            self.translate_expr(node.expect("the grammar gives each offset bound its expression"))
        };
        let start = if frame_options & START_UNBOUNDED_PRECEDING != 0 {
            ast::FrameBound::UnboundedPreceding
        } else if frame_options & START_CURRENT_ROW != 0 {
            ast::FrameBound::CurrentRow
        } else if frame_options & START_OFFSET_PRECEDING != 0 {
            let expr = offset(start_offset)?;
            ast::FrameBound::Preceding(Box::new(expr))
        } else if frame_options & START_OFFSET_FOLLOWING != 0 {
            let expr = offset(start_offset)?;
            ast::FrameBound::Following(Box::new(expr))
        } else {
            ast::FrameBound::UnboundedPreceding
        };

        let end = if frame_options & BETWEEN != 0 {
            let end_bound = if frame_options & END_UNBOUNDED_FOLLOWING != 0 {
                ast::FrameBound::UnboundedFollowing
            } else if frame_options & END_CURRENT_ROW != 0 {
                ast::FrameBound::CurrentRow
            } else if frame_options & END_OFFSET_PRECEDING != 0 {
                let expr = offset(end_offset)?;
                ast::FrameBound::Preceding(Box::new(expr))
            } else if frame_options & END_OFFSET_FOLLOWING != 0 {
                let expr = offset(end_offset)?;
                ast::FrameBound::Following(Box::new(expr))
            } else {
                ast::FrameBound::CurrentRow
            };
            Some(end_bound)
        } else {
            None
        };

        let exclude = if frame_options & EXCLUDE_CURRENT_ROW != 0 {
            Some(ast::FrameExclude::CurrentRow)
        } else if frame_options & EXCLUDE_GROUP != 0 {
            Some(ast::FrameExclude::Group)
        } else if frame_options & EXCLUDE_TIES != 0 {
            Some(ast::FrameExclude::Ties)
        } else {
            None
        };

        Ok(Some(ast::FrameClause {
            mode,
            start,
            end,
            exclude,
        }))
    }

    fn translate_case_expr(&self, case_expr: View<'_, CaseExpr>) -> Result<ast::Expr, ParseError> {
        // Translate optional base expression (CASE <expr> WHEN ...)
        let base = if let Some(arg) = case_expr.arg() {
            Some(Box::new(self.translate_expr(arg)?))
        } else {
            None
        };

        // Translate WHEN/THEN pairs
        let mut when_then_pairs = Vec::new();
        for arg in case_expr.args() {
            match arg {
                Some(NodeRef::CaseWhen(case_when)) => {
                    let when_expr = if let Some(expr) = case_when.expr() {
                        Box::new(self.translate_expr(expr)?)
                    } else {
                        return Err(ParseError::internal_error(
                            "CASE WHEN missing condition".to_string(),
                        ));
                    };
                    let then_expr = if let Some(result) = case_when.result() {
                        Box::new(self.translate_expr(result)?)
                    } else {
                        return Err(ParseError::internal_error(
                            "CASE WHEN missing THEN result".to_string(),
                        ));
                    };
                    when_then_pairs.push((when_expr, then_expr));
                }
                _ => {
                    return Err(ParseError::internal_error(
                        "Expected CaseWhen node in CASE expression".to_string(),
                    ));
                }
            }
        }

        // Translate optional ELSE expression
        let else_expr = if let Some(defresult) = case_expr.defresult() {
            Some(Box::new(self.translate_expr(defresult)?))
        } else {
            None
        };

        Ok(ast::Expr::Case {
            base,
            when_then_pairs,
            else_expr,
        })
    }

    fn translate_group_by(
        &self,
        group_clause: ListRef<'_>,
        having_clause: Option<NodeRef<'_>>,
    ) -> Result<Option<GroupBy>, ParseError> {
        if group_clause.is_empty() && having_clause.is_none() {
            return Ok(None);
        }

        let mut exprs: Vec<Box<ast::Expr>> = Vec::new();
        for node in group_clause {
            self.translate_group_by_item(expression_node(node)?, &mut exprs)?;
        }

        let having = if let Some(having_node) = having_clause {
            Some(Box::new(self.translate_expr(having_node)?))
        } else {
            None
        };

        Ok(Some(GroupBy { exprs, having }))
    }

    /// Adds the expressions of one GROUP BY item. `GROUP BY (a, b)` groups by `a` and by `b`,
    /// not by a row value.
    fn translate_group_by_item(
        &self,
        node: NodeRef<'_>,
        exprs: &mut impl Extend<Box<ast::Expr>>,
    ) -> Result<(), ParseError> {
        if let NodeRef::RowExpr(row) = node {
            if row.row_format() == pg_ast::CoercionForm::CoerceImplicitCast {
                for arg in row.args() {
                    self.translate_group_by_item(expression_node(arg)?, exprs)?;
                }
                return Ok(());
            }
        }
        exprs.extend([Box::new(self.translate_expr(node)?)]);
        Ok(())
    }

    fn translate_sublink(&self, sub_link: View<'_, SubLink>) -> Result<ast::Expr, ParseError> {
        use pg_ast::SubLinkType;

        let subselect_node = sub_link
            .subselect()
            .ok_or_else(|| ParseError::internal_error("SubLink missing subselect".to_string()))?;
        let select_stmt = match subselect_node {
            NodeRef::SelectStmt(s) => s,
            _ => {
                return Err(ParseError::internal_error(
                    "SubLink subselect is not a SelectStmt".to_string(),
                ));
            }
        };
        let test_expr = || {
            let test = sub_link
                .testexpr()
                .ok_or_else(|| ParseError::internal_error("SubLink missing testexpr"))?;
            self.translate_operand(test)
        };
        match sub_link.sub_link_type() {
            SubLinkType::ExistsSublink => Ok(ast::Expr::Exists(Box::new(
                self.translate_exists_subquery(select_stmt)?,
            ))),
            SubLinkType::ExprSublink => Ok(ast::Expr::Subquery(Box::new(
                self.translate_select(select_stmt)?,
            ))),
            SubLinkType::ArraySublink => Ok(unresolved(ast::Unresolved::ArraySubLink(Box::new(
                self.translate_select(select_stmt)?,
            )))),
            // `x IN (subquery)` has no operator name. It means `x = ANY (subquery)`.
            SubLinkType::AnySublink
                if sub_link.oper_name().is_empty()
                    || operator_name(sub_link.oper_name())?
                        == ast::OperatorName::unqualified("=") =>
            {
                Ok(ast::Expr::InSelect {
                    lhs: Box::new(test_expr()?),
                    not: false,
                    rhs: Box::new(self.translate_select(select_stmt)?),
                })
            }
            SubLinkType::AnySublink | SubLinkType::AllSublink => {
                Ok(unresolved(ast::Unresolved::Quantified {
                    name: operator_name(sub_link.oper_name())?,
                    all: sub_link.sub_link_type() == SubLinkType::AllSublink,
                    left: test_expr()?,
                    right: ast::Expr::Subquery(Box::new(self.translate_select(select_stmt)?)),
                }))
            }
            other => Err(ParseError::internal_error(format!(
                "unexpected SubLink type {other:?}"
            ))),
        }
    }

    /// EXISTS only checks whether its subquery returns a row, and PostgreSQL
    /// lets that subquery select no columns: `EXISTS (SELECT FROM t)`. A Turso
    /// SELECT needs a column, so such a subquery selects the constant 1.
    fn translate_exists_subquery(
        &self,
        select: View<'_, SelectStmt>,
    ) -> Result<ast::Select, ParseError> {
        if !select.target_list().is_empty()
            || !select.values_lists().is_empty()
            || is_set_operation(select)
        {
            return self.translate_select(select);
        }
        reject_positions_in_empty_select_list(select)?;
        // The statement is changed in a copy of its tree.
        let mut tree = select.ast().clone();
        let one = tree.alloc(pg_ast::AConst {
            val: Some(pg_ast::Value::Integer(pg_ast::Integer { ival: 1 })),
            ..Default::default()
        });
        let target = tree.alloc(pg_ast::ResTarget {
            val: Some(one.node()),
            ..Default::default()
        });
        let target_list = tree.lists_mut().list_make(&[Some(target.node())]);
        tree.get_mut(select.id()).target_list = target_list;
        self.translate_select(built(&tree, select.id())?)
    }

    fn translate_with_clause(
        &self,
        with_clause: Option<View<'_, WithClause>>,
    ) -> Result<Option<ast::With>, ParseError> {
        let with_clause = match with_clause {
            Some(w) => w,
            None => return Ok(None),
        };

        let cte_nodes = with_clause
            .ctes()
            .iter()
            .map(|cte_node| match cte_node {
                Some(NodeRef::CommonTableExpr(cte)) => Ok(cte),
                _ => Err(ParseError::internal_error(
                    "Expected CommonTableExpr in WITH clause",
                )),
            })
            .collect::<Result<Vec<_>, ParseError>>()?;
        // PostgreSQL checks CTE names and recursive query shapes first, also for an unused CTE.
        for (index, cte) in cte_nodes.iter().enumerate() {
            if cte_nodes[..index]
                .iter()
                .any(|earlier| earlier.ctename() == cte.ctename())
            {
                return Err(ParseError::sqlstate(
                    ERRCODE_DUPLICATE_ALIAS,
                    format!(
                        "WITH query name \"{}\" specified more than once",
                        cte.ctename().unwrap_or_default()
                    ),
                ));
            }
        }
        if with_clause.recursive() {
            let recursive = crate::recursion::check_recursive_with(&cte_nodes)?;
            for (cte, recursive) in cte_nodes.iter().zip(recursive) {
                if recursive {
                    check_engine_runs_recursive_term(*cte)?;
                }
            }
        }

        let mut ctes = Vec::new();
        for cte in cte_nodes {
            let tbl_name = exact_name(cte.ctename().unwrap_or_default());

            // PostgreSQL evaluates SEARCH/CYCLE by adding computed columns to
            // the recursion; silently dropping them would change results (and
            // a CYCLE clause is often what makes the query terminate at all).
            if cte.search_clause().is_some() {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "SEARCH clause on a common table expression is not supported",
                ));
            }
            if cte.cycle_clause().is_some() {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "CYCLE clause on a common table expression is not supported",
                ));
            }

            // Translate column aliases if specified
            let columns: Vec<ast::IndexedColumn> = cte
                .aliascolnames()
                .iter()
                .filter_map(|n| match n {
                    Some(NodeRef::String(s)) => Some(ast::IndexedColumn {
                        col_name: exact_name(s.sval()),
                        collation_name: None,
                        order: None,
                    }),
                    _ => None,
                })
                .collect();

            // Translate the CTE query
            let cte_query = cte
                .ctequery()
                .ok_or_else(|| ParseError::internal_error("CTE missing query body"))?;
            let select = match cte_query {
                NodeRef::SelectStmt(select_stmt) => self.translate_select(select_stmt)?,
                _ => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        "CTE query is not a SELECT statement",
                    ));
                }
            };

            let materialized = match cte.ctematerialized() {
                pg_ast::CteMaterialize::Default => ast::Materialized::Any,
                pg_ast::CteMaterialize::Always => ast::Materialized::Yes,
                pg_ast::CteMaterialize::Never => ast::Materialized::No,
            };

            ctes.push(ast::CommonTableExpr {
                tbl_name,
                columns,
                materialized,
                select,
            });
        }

        Ok(Some(ast::With {
            recursive: with_clause.recursive(),
            ctes,
        }))
    }

    fn translate_select_limit(
        &self,
        select: View<'_, SelectStmt>,
    ) -> Result<Option<ast::Limit>, ParseError> {
        if select.limit_option() == pg_ast::LimitOption::WithTies {
            return Err(ParseError::not_supported("FETCH FIRST ... WITH TIES")
                .with_hint("Filter on rank() OVER (ORDER BY ...) <= n in a subquery, using the query's ORDER BY in OVER."));
        }
        self.translate_limit(select.limit_count(), select.limit_offset())
    }

    /// LIMIT and OFFSET, each as the statement writes it.
    fn translate_limit(
        &self,
        limit_count: Option<NodeRef<'_>>,
        limit_offset: Option<NodeRef<'_>>,
    ) -> Result<Option<ast::Limit>, ParseError> {
        let translate = |node: Option<NodeRef<'_>>| {
            node.map(|node| self.translate_expr(node).map(Box::new))
                .transpose()
        };
        Ok(match (translate(limit_count)?, translate(limit_offset)?) {
            (None, None) => None,
            (Some(expr), offset) => Some(ast::Limit { expr, offset }),
            // OFFSET without LIMIT. `ast::Limit` needs a count, and a NULL count limits nothing
            // (PostgreSQL writes LIMIT ALL the same way).
            (None, offset) => Some(ast::Limit {
                expr: Box::new(ast::Expr::Literal(ast::Literal::Null)),
                offset,
            }),
        })
    }

    /// `from_clause` is the FROM clause of an UPDATE, whose tables RETURNING can
    /// name. It is empty for other statements.
    fn translate_returning(
        &self,
        returning_clause: Option<View<'_, ReturningClause>>,
        target: View<'_, RangeVar>,
        from_clause: ListRef<'_>,
    ) -> Result<Vec<ast::ResultColumn>, ParseError> {
        let Some(returning_clause) = returning_clause else {
            return Ok(vec![]);
        };
        if !returning_clause.options().is_empty() {
            return Err(ParseError::not_supported(
                "RETURNING with OLD or NEW aliases",
            ));
        }
        let returning_list = returning_clause.exprs();
        if returning_list.is_empty() {
            return Ok(vec![]);
        }
        let target_qualifiers: &[&str] = match target.alias() {
            Some(alias) if !alias.aliasname().unwrap_or_default().is_empty() => {
                &[alias.aliasname().unwrap_or_default()]
            }
            _ if target.schemaname().unwrap_or_default().is_empty() => {
                &[target.relname().unwrap_or_default()]
            }
            _ => &[
                target.relname().unwrap_or_default(),
                target.schemaname().unwrap_or_default(),
            ],
        };
        let mut columns = Vec::with_capacity(returning_list.len());
        for node in returning_list {
            if names_old_or_new_row(node, target_qualifiers) {
                return Err(ParseError::not_supported(
                    "old or new as a row name in RETURNING",
                ));
            }
            if is_star_qualified_by(node, target_qualifiers) {
                columns.push(ast::ResultColumn::Star);
                continue;
            }
            if let Some(error) = star_qualified_by_other_table(node, target, from_clause) {
                return Err(error);
            }
            columns.extend(self.translate_target_list([node])?);
        }
        Ok(columns)
    }

    fn translate_on_conflict(
        &self,
        on_conflict: Option<View<'_, OnConflictClause>>,
    ) -> Result<Option<Box<ast::Upsert>>, ParseError> {
        use pg_ast::OnConflictAction;

        let clause = match on_conflict {
            Some(c) => c,
            None => return Ok(None),
        };

        let action = clause.action();

        let do_clause = match action {
            OnConflictAction::OnconflictNothing => ast::UpsertDo::Nothing,
            OnConflictAction::OnconflictUpdate => {
                // Translate SET assignments from target_list
                let mut sets = Vec::new();
                for target_node in clause.target_list() {
                    match target_node {
                        Some(NodeRef::ResTarget(res_target)) => {
                            if !res_target.indirection().is_empty() {
                                return Err(ParseError::not_supported(
                                    "ON CONFLICT DO UPDATE of an array element or composite field",
                                ));
                            }
                            let val = res_target.val().ok_or_else(|| {
                                ParseError::internal_error("ON CONFLICT SET missing value")
                            })?;
                            self.push_set(
                                &mut sets,
                                exact_name(res_target.name().unwrap_or_default()),
                                val,
                            )?;
                        }
                        _ => {
                            return Err(ParseError::internal_error(
                                "Unexpected node in ON CONFLICT SET",
                            ));
                        }
                    }
                }

                reject_duplicate_columns(
                    sets.iter()
                        .flat_map(|s| s.col_names.iter().map(|n| n.as_str())),
                    "ON CONFLICT DO UPDATE",
                    ERRCODE_SYNTAX_ERROR,
                )?;
                let where_clause = if let Some(wc) = clause.where_clause() {
                    Some(Box::new(self.translate_expr(wc)?))
                } else {
                    None
                };

                ast::UpsertDo::Set { sets, where_clause }
            }
            other => unreachable!("the grammar gives no ON CONFLICT action {other:?}"),
        };

        // Translate conflict target (the columns in ON CONFLICT (col1, col2))
        let index = if let Some(infer) = clause.infer() {
            if !infer.conname().unwrap_or_default().is_empty() {
                return Err(ParseError::not_supported("ON CONFLICT ON CONSTRAINT")
                    .with_hint("Name the constraint's columns instead: ON CONFLICT (col, ...)."));
            }
            if !infer.index_elems().is_empty() {
                let targets: Vec<ast::SortedColumn> = infer
                    .index_elems()
                    .iter()
                    .map(|elem| match elem {
                        Some(NodeRef::IndexElem(idx_elem)) => {
                            // PostgreSQL refuses an order before it reads the element.
                            if idx_elem.ordering() != pg_ast::SortByDir::SortbyDefault {
                                return Err(ParseError::sqlstate(
                                    ERRCODE_INVALID_COLUMN_REFERENCE,
                                    "ASC/DESC is not allowed in ON CONFLICT clause",
                                ));
                            }
                            if idx_elem.nulls_ordering() != pg_ast::SortByNulls::SortbyNullsDefault
                            {
                                return Err(ParseError::sqlstate(
                                    ERRCODE_INVALID_COLUMN_REFERENCE,
                                    "NULLS FIRST/LAST is not allowed in ON CONFLICT clause",
                                ));
                            }
                            reject_index_elem_clauses(idx_elem, "an ON CONFLICT target")?;
                            if idx_elem.name().unwrap_or_default().is_empty() {
                                return Err(ParseError::not_supported(
                                    "an expression in an ON CONFLICT target",
                                ));
                            }
                            // FIXME(pg-catalog): PostgreSQL matches the index key's collation.
                            // The index key collations in the catalog replace this refusal.
                            if !idx_elem.collation().is_empty() {
                                return Err(ParseError::not_supported(
                                    "a COLLATE in an ON CONFLICT target",
                                ));
                            }
                            Ok(ast::SortedColumn {
                                expr: Box::new(ast::Expr::Id(exact_name(
                                    idx_elem.name().unwrap_or_default(),
                                ))),
                                order: None,
                                nulls: None,
                            })
                        }
                        _ => Err(ParseError::internal_error(
                            "ON CONFLICT: unexpected conflict target",
                        )),
                    })
                    .collect::<Result<_, _>>()?;

                let where_clause = if let Some(wc) = infer.where_clause() {
                    Some(Box::new(self.translate_expr(wc)?))
                } else {
                    None
                };

                Some(ast::UpsertIndex {
                    targets,
                    where_clause,
                })
            } else {
                None
            }
        } else {
            None
        };

        Ok(Some(Box::new(ast::Upsert {
            index,
            do_clause,
            next: None,
        })))
    }

    /// Adds the assignment of `val` to `col_name` to the SET clause `sets`.
    /// PostgreSQL splits `SET (a, b) = source` into one target per column, each
    /// holding a `MultiAssignRef` with the column's position in the list.
    fn push_set(
        &self,
        sets: &mut Vec<ast::Set>,
        col_name: ast::Name,
        val: NodeRef<'_>,
    ) -> Result<(), ParseError> {
        let NodeRef::MultiAssignRef(multi_assign) = val else {
            sets.push(ast::Set {
                col_names: vec![col_name],
                expr: Box::new(self.translate_expr(val)?),
            });
            return Ok(());
        };
        if multi_assign.colno() > 1 {
            let set = sets
                .last_mut()
                .filter(|set| set.col_names.len() as i32 + 1 == multi_assign.colno())
                .ok_or_else(|| ParseError::internal_error("MultiAssignRef column out of order"))?;
            set.col_names.push(col_name);
            return Ok(());
        }
        let source = multi_assign
            .source()
            .ok_or_else(|| ParseError::internal_error("MultiAssignRef missing source"))?;
        let expr = match source {
            NodeRef::RowExpr(row) => self.translate_row(row)?,
            NodeRef::SubLink(_) => self.translate_expr(source)?,
            _ => return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "source for a multiple-column UPDATE item must be a sub-SELECT or ROW() expression",
            )),
        };
        sets.push(ast::Set {
            col_names: vec![col_name],
            expr: Box::new(expr),
        });
        Ok(())
    }

    fn translate_row(&self, row: View<'_, RowExpr>) -> Result<ast::Expr, ParseError> {
        let values = row
            .args()
            .iter()
            .map(|arg| self.translate_expr(expression_node(arg)?).map(Box::new))
            .collect::<Result<_, _>>()?;
        Ok(ast::Expr::Parenthesized(values))
    }

    /// The ORDER BY of a SELECT, where a constant must be an integer that is a position in
    /// the select list.
    fn translate_select_order_by(
        &self,
        sort_clause: ListRef<'_>,
    ) -> Result<Vec<ast::SortedColumn>, ParseError> {
        let sort_exprs = sort_clause
            .iter()
            .filter_map(|node| match node {
                Some(NodeRef::SortBy(sort_by)) => sort_by.node(),
                _ => None,
            })
            .map(Some);
        Self::reject_constant_that_is_not_a_position(sort_exprs, "ORDER BY")?;
        self.translate_order_by(sort_clause)
    }

    fn reject_constant_that_is_not_a_position<'a>(
        exprs: impl IntoIterator<Item = Option<NodeRef<'a>>>,
        clause: &str,
    ) -> Result<(), ParseError> {
        use pg_ast::view::a_const::Val;

        for expr in exprs {
            match expr {
                Some(NodeRef::AConst(constant))
                    if !matches!(constant.val(), Some(Val::Ival(_))) =>
                {
                    return Err(ParseError::sqlstate(
                        ERRCODE_SYNTAX_ERROR,
                        format!("non-integer constant in {clause}"),
                    ));
                }
                Some(NodeRef::AConst(_)) => {}
                _ if Self::is_integer_constant_with_sign_or_collation(expr) => {
                    return Err(ParseError::not_supported(format!(
                        "an integer constant with a sign or a COLLATE in {clause}"
                    )));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Whether the expression is an integer constant under unary `+`, unary `-` or COLLATE,
    /// such as `+1`. The engine would read it as a position in the select list.
    fn is_integer_constant_with_sign_or_collation(expr: Option<NodeRef<'_>>) -> bool {
        use pg_ast::view::a_const::Val;
        use pg_ast::AExprKind;

        match expr {
            Some(NodeRef::AConst(constant)) => matches!(constant.val(), Some(Val::Ival(_))),
            Some(NodeRef::CollateClause(collate)) => {
                Self::is_integer_constant_with_sign_or_collation(collate.arg())
            }
            Some(NodeRef::AExpr(a_expr)) => {
                let is_sign = a_expr.kind() == AExprKind::AexprOp
                    && a_expr.lexpr().is_none()
                    && a_expr.name().len() == 1
                    && matches!(
                        a_expr.name().first(),
                        Some(Some(NodeRef::String(name))) if name.sval() == "+" || name.sval() == "-"
                    );
                is_sign
                    && a_expr.rexpr().is_some()
                    && Self::is_integer_constant_with_sign_or_collation(a_expr.rexpr())
            }
            _ => false,
        }
    }

    fn translate_order_by(
        &self,
        sort_clause: ListRef<'_>,
    ) -> Result<Vec<ast::SortedColumn>, ParseError> {
        let mut sorted_columns = Vec::new();
        for node in sort_clause {
            match node {
                Some(NodeRef::SortBy(sort_by)) => {
                    let expr = if let Some(sort_node) = sort_by.node() {
                        Box::new(self.translate_expr(sort_node)?)
                    } else {
                        return Err(ParseError::internal_error(
                            "Missing sort expression".to_string(),
                        ));
                    };

                    let order = match sort_by.sortby_dir() {
                        pg_ast::SortByDir::SortbyAsc => Some(ast::SortOrder::Asc),
                        pg_ast::SortByDir::SortbyDesc => Some(ast::SortOrder::Desc),
                        pg_ast::SortByDir::SortbyUsing => {
                            // FIXME(pg-catalog): `ORDER BY x USING op` needs the btree family of
                            // `op` (pg_amop). A sort key with the operator name replaces this.
                            return Err(ParseError::not_supported("ORDER BY ... USING operator"));
                        }
                        _ => None, // Default or undefined
                    };

                    let nulls = Self::translate_nulls_order(sort_by.sortby_nulls(), order);
                    sorted_columns.push(ast::SortedColumn { expr, order, nulls });
                }
                other => unreachable!("the grammar gives no ORDER BY item {other:?}"),
            }
        }
        Ok(sorted_columns)
    }

    /// The NULL order of a sort key. A key written without NULLS FIRST or NULLS LAST gets
    /// PostgreSQL's default: NULLs last for ASC and first for DESC.
    fn translate_nulls_order(
        nulls: pg_ast::SortByNulls,
        order: Option<ast::SortOrder>,
    ) -> Option<ast::NullsOrder> {
        match nulls {
            pg_ast::SortByNulls::SortbyNullsFirst => Some(ast::NullsOrder::First),
            pg_ast::SortByNulls::SortbyNullsLast => Some(ast::NullsOrder::Last),
            pg_ast::SortByNulls::SortbyNullsDefault => Some(Self::postgres_default_nulls_order(
                order.unwrap_or(ast::SortOrder::Asc),
            )),
        }
    }

    /// PostgreSQL's NULL order for an index column without NULLS FIRST or NULLS LAST: NULLs
    /// last for ASC and first for DESC.
    pub fn postgres_default_nulls_order(order: ast::SortOrder) -> ast::NullsOrder {
        match order {
            ast::SortOrder::Asc => ast::NullsOrder::Last,
            ast::SortOrder::Desc => ast::NullsOrder::First,
        }
    }

    fn translate_bool_expr(&self, bool_expr: View<'_, BoolExpr>) -> Result<ast::Expr, ParseError> {
        use pg_ast::BoolExprType;

        if bool_expr.args().is_empty() {
            return Err(ParseError::internal_error(
                "BoolExpr must have at least 1 argument".to_string(),
            ));
        }
        let args: Vec<_> = bool_expr.args().iter().collect();

        match &bool_expr.boolop() {
            BoolExprType::NotExpr => {
                if args.len() != 1 {
                    return Err(ParseError::internal_error(
                        "NOT expression must have exactly 1 argument".to_string(),
                    ));
                }
                let operand = Box::new(self.translate_operand(expression_node(args[0])?)?);
                Ok(ast::Expr::Unary(ast::UnaryOperator::Not, operand))
            }
            BoolExprType::AndExpr => {
                if args.len() < 2 {
                    return Err(ParseError::internal_error(
                        "AND expression must have at least 2 arguments".to_string(),
                    ));
                }
                let mut result = self.translate_operand(expression_node(args[0])?)?;
                for &arg in &args[1..] {
                    let right = self.translate_operand(expression_node(arg)?)?;
                    result =
                        ast::Expr::Binary(Box::new(result), ast::Operator::And, Box::new(right));
                }
                Ok(result)
            }
            BoolExprType::OrExpr => {
                if args.len() < 2 {
                    return Err(ParseError::internal_error(
                        "OR expression must have at least 2 arguments".to_string(),
                    ));
                }
                let mut result = self.translate_operand(expression_node(args[0])?)?;
                for &arg in &args[1..] {
                    let right = self.translate_operand(expression_node(arg)?)?;
                    result =
                        ast::Expr::Binary(Box::new(result), ast::Operator::Or, Box::new(right));
                }
                Ok(result)
            }
        }
    }

    /// An operand of an operator or test, in parentheses when it is itself an operator or test.
    /// Without them, `(1+2)*3` in a stored DEFAULT would print as `1 + 2 * 3`.
    fn translate_operand(&self, node: NodeRef<'_>) -> Result<ast::Expr, ParseError> {
        let expr = self.translate_expr(node)?;
        let is_written_without_brackets = match &expr {
            ast::Expr::Binary(..)
            | ast::Expr::Unary(..)
            | ast::Expr::Between { .. }
            | ast::Expr::IsNull(_)
            | ast::Expr::NotNull(_)
            | ast::Expr::InList { .. }
            | ast::Expr::InSelect { .. }
            | ast::Expr::Collate(..) => true,
            ast::Expr::Unresolved(unresolved) => matches!(
                **unresolved,
                ast::Unresolved::Operator { .. }
                    | ast::Unresolved::Quantified { .. }
                    | ast::Unresolved::BooleanTest { .. }
                    | ast::Unresolved::BetweenSymmetric { .. }
            ),
            _ => false,
        };
        Ok(if is_written_without_brackets {
            ast::Expr::Parenthesized(vec![Box::new(expr)])
        } else {
            expr
        })
    }

    fn translate_create_sequence(
        &self,
        seq: View<'_, CreateSeqStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        let relation = seq
            .sequence()
            .ok_or_else(|| ParseError::internal_error("CREATE SEQUENCE missing name"))?;
        let seq_name = self.qualified_name_from_range_var(relation)?;
        reject_temporary(relation, "CREATE TEMPORARY SEQUENCE")?;

        let options = SequenceOptions::new(seq.options(), None)?;
        Ok(ast::Stmt::CreateSequence {
            if_not_exists: seq.if_not_exists(),
            seq_name,
            start: options.start,
            increment: options.increment,
            min_value: options.min_value,
            max_value: options.max_value,
            cycle: options.cycle,
            data_type: Some(
                options
                    .other_schema_type
                    .unwrap_or_else(|| options.data_type.ast_type()),
            ),
        })
    }
}

fn alias_column_names(alias: View<'_, Alias>) -> Result<Vec<String>, ParseError> {
    alias
        .colnames()
        .iter()
        .map(|n| match n {
            Some(NodeRef::String(s)) => Ok(s.sval().to_string()),
            _ => Err(ParseError::internal_error("invalid column alias")),
        })
        .collect()
}

fn rename_result_columns(
    select: &mut ast::Select,
    alias: &str,
    mut names: Vec<String>,
) -> Result<(), ParseError> {
    if names.is_empty() {
        return Ok(());
    }
    if let Some(columns) = result_column_names(select) {
        if names.len() > columns.len() {
            return Err(ParseError::sqlstate(
                ERRCODE_INVALID_COLUMN_REFERENCE,
                format!(
                    "table \"{alias}\" has {} columns available but {} columns specified",
                    columns.len(),
                    names.len()
                ),
            ));
        }
        for column in columns.into_iter().skip(names.len()) {
            names.push(column.ok_or_else(|| {
                ParseError::sqlstate(ERRCODE_FEATURE_NOT_SUPPORTED,
                    "a column alias list shorter than the subquery's unnamed columns is not supported",
                )
            })?);
        }
    }
    let words: Vec<String> = select
        .to_string()
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(str::to_lowercase)
        .collect();
    let cte_name = std::iter::once(alias.to_string())
        .chain((0..).map(|i| format!("__column_alias_list_{i}")))
        .find(|name| !words.contains(&name.to_lowercase()))
        .expect("an unused name exists");
    let inner = std::mem::replace(
        select,
        ast::Select {
            with: None,
            body: ast::SelectBody {
                select: ast::OneSelect::Values(vec![]),
                compounds: vec![],
            },
            order_by: vec![],
            limit: None,
        },
    );
    *select = ast::Select {
        with: Some(ast::With {
            recursive: false,
            ctes: vec![ast::CommonTableExpr {
                tbl_name: exact_name(&cte_name),
                columns: names
                    .iter()
                    .map(|name| ast::IndexedColumn {
                        col_name: exact_name(name),
                        collation_name: None,
                        order: None,
                    })
                    .collect(),
                materialized: ast::Materialized::Any,
                select: inner,
            }],
        }),
        body: ast::SelectBody {
            select: ast::OneSelect::Select {
                distinctness: None,
                columns: vec![ast::ResultColumn::Star],
                from: Some(ast::FromClause {
                    select: Box::new(ast::SelectTable::Table(
                        ast::QualifiedName::single(exact_name(&cte_name)),
                        None,
                        None,
                    )),
                    joins: vec![],
                }),
                where_clause: None,
                group_by: None,
                window_clause: vec![],
            },
            compounds: vec![],
        },
        order_by: vec![],
        limit: None,
    };
    Ok(())
}

fn result_column_names(select: &ast::Select) -> Option<Vec<Option<String>>> {
    match &select.body.select {
        ast::OneSelect::Values(rows) => Some(
            (1..=rows.first()?.len())
                .map(|i| Some(format!("column{i}")))
                .collect(),
        ),
        ast::OneSelect::Select { columns, .. } => columns
            .iter()
            .map(|column| match column {
                ast::ResultColumn::Expr(
                    _,
                    Some(
                        ast::As::As(name)
                        | ast::As::Elided(name)
                        | ast::As::ImplicitColumnName(name),
                    ),
                ) => Some(Some(name.as_str().to_string())),
                ast::ResultColumn::Expr(expr, None) => Some(match expr.as_ref() {
                    ast::Expr::Id(name) | ast::Expr::Qualified(_, name) => {
                        Some(name.as_str().to_string())
                    }
                    _ => None,
                }),
                _ => None,
            })
            .collect(),
    }
}

/// The column that the expression of the CHECK constraint `constraint` names,
/// if the expression names exactly one column. PostgreSQL puts that column in
/// the name that it chooses for a CHECK constraint without a name.
fn check_constraint_column(constraint: View<'_, Constraint>) -> Option<String> {
    let mut columns = Vec::new();
    if let Some(node) = constraint.raw_expr() {
        for node in node.descendants() {
            if let NodeRef::ColumnRef(column) = node {
                if let Some(name) = last_string(column.fields()) {
                    if !columns.contains(&name) {
                        columns.push(name);
                    }
                }
            }
        }
    }
    if columns.len() == 1 {
        columns.pop()
    } else {
        None
    }
}

fn join_keeps_unmatched_right_rows(join: &ast::JoinedSelectTable) -> bool {
    matches!(
        join.operator,
        ast::JoinOperator::TypedJoin(Some(join_type)) if join_type.contains(ast::JoinType::RIGHT)
    )
}

/// The integer type of a sequence, which gives the range of its values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SequenceDataType {
    Smallint,
    Integer,
    #[default]
    Bigint,
}

impl SequenceDataType {
    /// The sequence type of a pg_type name.
    // FIXME(pg-catalog): compares names, not pg_type oids. A pg_type lookup replaces this.
    fn of_name(name: &str) -> Option<Self> {
        match name {
            "int2" => Some(Self::Smallint),
            "int4" => Some(Self::Integer),
            "int8" => Some(Self::Bigint),
            _ => None,
        }
    }

    /// The sequence type of an identity column of type `ty`.
    fn of_type(ty: &ast::Type) -> Option<Self> {
        if ty.size.is_some() || ty.array_dimensions > 0 {
            return None;
        }
        match ty.namespace.as_deref() {
            None => Self::of_name(&ty.name),
            Some(schema) if is_pg_catalog(schema) => Self::of_name(&ty.name),
            // A type of another schema is not one of the three integer types.
            Some(_) => None,
        }
    }

    /// The name that PostgreSQL gives the type, which is how `AS` writes it.
    fn name(self) -> &'static str {
        match self {
            Self::Smallint => "smallint",
            Self::Integer => "integer",
            Self::Bigint => "bigint",
        }
    }

    /// The sequence's integer type, named as in pg_type: `int2`, `int4` or `int8`.
    fn ast_type(self) -> ast::Type {
        let name = match self {
            Self::Smallint => "int2",
            Self::Integer => "int4",
            Self::Bigint => "int8",
        };
        ast::Type {
            namespace: None,
            name: name.to_string(),
            size: None,
            array_dimensions: 0,
        }
    }

    /// The smallest and the largest value of the type.
    fn range(self) -> (i64, i64) {
        match self {
            Self::Smallint => (i64::from(i16::MIN), i64::from(i16::MAX)),
            Self::Integer => (i64::from(i32::MIN), i64::from(i32::MAX)),
            Self::Bigint => (i64::MIN, i64::MAX),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SequenceOptions {
    data_type: SequenceDataType,
    /// The `AS` type when it names a schema other than pg_catalog. It is not one of the three
    /// integer types, so the catalog looks it up and refuses it, as PostgreSQL does.
    other_schema_type: Option<ast::Type>,
    start: Option<i64>,
    increment: Option<i64>,
    min_value: Option<i64>,
    max_value: Option<i64>,
    cycle: bool,
}

impl SequenceOptions {
    /// The options of a sequence of the type `data_type`, or of the type an `AS`
    /// option names.
    pub fn new<'a>(
        options: impl IntoIterator<Item = Option<NodeRef<'a>>>,
        data_type: Option<SequenceDataType>,
    ) -> Result<Self, ParseError> {
        let mut start = None;
        let mut increment = None;
        let mut min_value = None;
        let mut max_value = None;
        let mut cycle = false;

        let mut seen = std::collections::HashSet::new();
        let mut as_type_name = None;
        let mut cache = None;
        for opt_node in options {
            if let Some(NodeRef::DefElem(elem)) = opt_node {
                if matches!(
                    elem.defname().unwrap_or_default(),
                    "start" | "increment" | "minvalue" | "maxvalue"
                ) && elem.arg().is_some()
                    && extract_def_elem_int(elem).is_none()
                {
                    return Err(ParseError::not_supported(format!(
                        "this {} value in CREATE SEQUENCE",
                        elem.defname().unwrap_or_default().to_uppercase()
                    )));
                }
                let is_repeated = !seen.insert(elem.defname().unwrap_or_default())
                    || (elem.defname() == Some("as") && data_type.is_some());
                if is_repeated {
                    return Err(ParseError::conflicting_options());
                }
                match elem.defname().unwrap_or_default() {
                    "as" => {
                        let Some(NodeRef::TypeName(tn)) = elem.arg() else {
                            return Err(ParseError::internal_error(
                                "CREATE SEQUENCE AS: missing type",
                            ));
                        };
                        as_type_name = Some(tn);
                    }
                    "start" => {
                        start = extract_def_elem_int(elem);
                    }
                    "increment" => {
                        increment = extract_def_elem_int(elem);
                    }
                    "minvalue" => {
                        min_value = extract_def_elem_int(elem);
                    }
                    "maxvalue" => {
                        max_value = extract_def_elem_int(elem);
                    }
                    "cycle" => {
                        // pg_query emits Boolean(true) for CYCLE, Boolean(false) for NO CYCLE
                        cycle = extract_def_elem_bool(elem);
                    }
                    "cache" => {
                        cache = Some(extract_def_elem_int(elem));
                    }
                    "owned_by"
                        if matches!(
                            elem.arg(),
                            Some(NodeRef::List(l))
                                if extract_key_columns(l.items()).is_ok_and(|n| n == ["none"])
                        ) => {}
                    other => {
                        let error = ParseError::not_supported(format!(
                            "CREATE SEQUENCE option {}",
                            other.to_uppercase().replace('_', " ")
                        ));
                        return Err(if other == "owned_by" {
                            error.with_hint(
                                "Create the sequence, then run ALTER SEQUENCE ... OWNED BY.",
                            )
                        } else {
                            error
                        });
                    }
                }
            } else {
                return Err(ParseError::internal_error(
                    "CREATE SEQUENCE: unexpected option node",
                ));
            }
        }

        // The type of an identity column, or an `AS` type, narrows the default
        // bound in the sequence's direction, and bounds the values that the
        // statement gives. Without a type the range is that of bigint.
        let mut other_schema_type = None;
        let declared = match (as_type_name, data_type) {
            (Some(type_name), _) => match sequence_data_type(type_name)? {
                Ok(data_type) => Some(data_type),
                Err(ty) => {
                    other_schema_type = Some(ty);
                    None
                }
            },
            (None, declared) => declared,
        };
        let data_type = declared.unwrap_or_default();
        if declared.is_some() {
            let (type_min, type_max) = data_type.range();
            for (option, value) in [("MINVALUE", min_value), ("MAXVALUE", max_value)] {
                if let Some(value) = value.filter(|v| !(type_min..=type_max).contains(v)) {
                    return Err(ParseError::sqlstate(
                        ERRCODE_INVALID_PARAMETER_VALUE,
                        format!(
                            "{option} ({value}) is out of range for sequence data type {}",
                            data_type.name()
                        ),
                    ));
                }
            }
            if increment.unwrap_or(1) > 0 {
                max_value.get_or_insert(type_max);
            } else {
                min_value.get_or_insert(type_min);
            }
        }

        match cache {
            None | Some(Some(1)) => {}
            Some(Some(cache)) if cache < 1 => {
                return Err(ParseError::sqlstate(
                    ERRCODE_INVALID_PARAMETER_VALUE,
                    format!("CACHE ({cache}) must be greater than zero"),
                ));
            }
            Some(Some(cache)) => {
                return Err(ParseError::not_supported(format!(
                    "CACHE {cache} (Turso sequences do not cache values, so CACHE must be 1)"
                )));
            }
            Some(None) => {
                return Err(ParseError::not_supported(
                    "this CACHE value in CREATE SEQUENCE",
                ));
            }
        }

        Ok(Self {
            data_type,
            other_schema_type,
            start,
            increment,
            min_value,
            max_value,
            cycle,
        })
    }
}

/// The integer type that `AS type` of a sequence names, or the type of another schema that it
/// names.
fn sequence_data_type(
    type_name: View<'_, TypeName>,
) -> Result<Result<SequenceDataType, ast::Type>, ParseError> {
    let names = extract_key_columns(type_name.names())?;
    let name = match names.as_slice() {
        [name] => name,
        [schema, name] if is_pg_catalog(schema) => name,
        [schema, name] => {
            return Ok(Err(ast::Type {
                namespace: Some(schema.clone()),
                name: name.clone(),
                size: None,
                array_dimensions: 0,
            }))
        }
        [_, _, _] => return Err(ParseError::not_supported("a cross-database reference")),
        _ => {
            return Err(ParseError::sqlstate(
                ERRCODE_SYNTAX_ERROR,
                format!(
                    "improper qualified name (too many dotted names): {}",
                    names.join(".")
                ),
            ))
        }
    };
    // FIXME(pg-catalog): chooses the type by name. PostgreSQL looks it up in pg_type first, so
    // an unknown name fails with 42704, not 22023. A pg_type lookup and an oid check replace this.
    let integer_type = SequenceDataType::of_name(name).ok_or_else(|| {
        ParseError::sqlstate(
            ERRCODE_INVALID_PARAMETER_VALUE,
            "sequence type must be smallint, integer, or bigint".to_string(),
        )
    })?;
    // int2, int4 and int8 take no modifier. The grammar gives a sequence type no array bounds.
    if !type_name.typmods().is_empty() {
        return Err(ParseError::syntax_error(format!(
            "type modifier is not allowed for type \"{name}\""
        )));
    }
    Ok(Ok(integer_type))
}

/// The sequence name an identity column's `SEQUENCE NAME` option gives, if
/// any, and the identity options without it. The name has to be in the
/// table's schema.
/// The name that `SEQUENCE NAME` of an identity column gives its sequence.
struct SequenceName {
    /// Only for a loaded table (mangled name). Else the sequence is in the table's schema.
    schema: Option<String>,
    name: String,
}

fn identity_sequence_name<'a>(
    options: ListRef<'a>,
    tbl_name: &ast::QualifiedName,
) -> Result<(Option<SequenceName>, Vec<Option<NodeRef<'a>>>), ParseError> {
    let mut sequence_name = None;
    let mut rest = Vec::new();
    for option in options {
        let Some(NodeRef::DefElem(elem)) = option else {
            rest.push(option);
            continue;
        };
        if elem.defname() != Some("sequence_name") {
            rest.push(option);
            continue;
        }
        let Some(NodeRef::List(list)) = elem.arg() else {
            return Err(ParseError::internal_error(
                "SEQUENCE NAME: missing name".to_string(),
            ));
        };
        let parts: Vec<&str> = list
            .items()
            .iter()
            .filter_map(|item| match item {
                Some(NodeRef::String(part)) => Some(part.sval()),
                _ => None,
            })
            .collect();
        let is_loaded = bare_table_name(tbl_name.name.as_str()) != tbl_name.name.as_str();
        let name = match parts.as_slice() {
            [name] => SequenceName {
                schema: None,
                name: name.to_string(),
            },
            // Stored text names the schema of a loaded table's sequence.
            [schema, name] if is_loaded => SequenceName {
                schema: Some(schema.to_string()),
                name: name.to_string(),
            },
            [schema, name] if *schema == serial_sequence_namespace(tbl_name) => SequenceName {
                schema: None,
                name: name.to_string(),
            },
            _ => {
                return Err(ParseError::not_supported(
                    "SEQUENCE NAME in a schema other than the table's",
                ))
            }
        };
        if sequence_name.replace(name).is_some() {
            return Err(ParseError::conflicting_options());
        }
    }
    Ok((sequence_name, rest))
}

/// `<table>_<column>_seq`, the name PostgreSQL gives the sequence of a serial
/// or identity column when nothing else has it.
fn default_serial_sequence_name(tbl_name: &ast::QualifiedName, column: &str) -> String {
    make_object_name(tbl_name.name.as_str(), Some(column), "seq")
}

/// The namespace of the sequences of the serial columns of table `tbl_name`:
/// the namespace of the table, or public when the table has none.
fn serial_sequence_namespace(tbl_name: &ast::QualifiedName) -> String {
    tbl_name
        .namespace
        .as_ref()
        .map(|namespace| namespace.as_str().to_string())
        .unwrap_or_else(|| "public".to_string())
}

/// The name of a table as the user knows it, for naming its constraints.
/// Core stores a table of a schema under `__turso_ns<id>_<name>` and the
/// stored text of a CREATE TABLE names it so; a constraint is named after
/// the bare name, as PostgreSQL names it. See docs/internals/namespaces.md.
pub(crate) fn bare_table_name(name: &str) -> &str {
    let Some(rest) = strip_mangled_prefix(name) else {
        return name;
    };
    let digits = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    match rest[digits..].strip_prefix('_') {
        Some(bare) if digits > 0 => bare,
        _ => name,
    }
}

pub fn is_catalog_table_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "pg_class"
            | "pg_namespace"
            | "pg_attribute"
            | "pg_roles"
            | "pg_auth_members"
            | "pg_proc"
            | "pg_database"
            | "pg_am"
            | "pg_type"
            | "pg_collation"
            | "pg_attrdef"
            | "pg_description"
            | "pg_enum"
            | "pg_seclabels"
            | "pg_publication"
            | "pg_publication_namespace"
            | "pg_publication_rel"
            | "pg_sequence"
            | "pg_sequences"
            | "pg_constraint"
            | "pg_index"
            | "pg_inherits"
            | "pg_rewrite"
            | "pg_foreign_table"
            | "pg_partitioned_table"
            | "pg_trigger"
            | "pg_policy"
            | "pg_settings"
            | "pg_extension"
            | "pg_depend"
            | "pg_tablespace"
            | "pg_init_privs"
            | "pg_parameter_acl"
            | "pg_statistic_ext"
            | "pg_cast"
            | "pg_transform"
            | "pg_language"
            | "pg_operator"
            | "pg_opclass"
            | "pg_opfamily"
            | "pg_ts_parser"
            | "pg_ts_template"
            | "pg_ts_dict"
            | "pg_ts_config"
            | "pg_foreign_data_wrapper"
            | "pg_foreign_server"
            | "pg_user_mapping"
            | "pg_default_acl"
            | "pg_conversion"
            | "pg_range"
            | "pg_event_trigger"
            | "pg_subscription"
            | "pg_largeobject_metadata"
            | "pg_amop"
            | "pg_amproc"
            | "pg_tables"
            | "pg_indexes"
            | "pg_policies"
    )
}

/// Whether `name` is a view of information_schema that tursopg has.
///
/// FIXME(pg-catalog): This hand-codes the information_schema views that
/// tursopg implements. A lookup of the name in pg_class, in the
/// information_schema namespace, would replace it.
pub fn is_information_schema_view(name: &str) -> bool {
    matches!(
        name,
        "schemata" | "tables" | "columns" | "column_privileges"
    )
}

/// Whether `name` is a table or view of pg_catalog. `name` is compared as
/// PostgreSQL compares names, with its case, so the quoted name "PG_CLASS"
/// is not pg_class.
///
/// FIXME(pg-catalog): This hand-codes which names are relations of
/// pg_catalog, from the names that a FROM clause reads from the main
/// database. A lookup of the name in pg_class, in the pg_catalog
/// namespace, would replace it.
pub fn is_catalog_relation_name(name: &str) -> bool {
    // Every catalog name is in lowercase.
    !name.bytes().any(|byte| byte.is_ascii_uppercase()) && is_catalog_table_name(name)
}

/// Whether the catalog relation `name` is a view in PostgreSQL. PostgreSQL
/// rejects DML on these views because they do not read a single table, and
/// it does so before it checks privileges.
pub fn is_catalog_view_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "pg_roles"
            | "pg_seclabels"
            | "pg_sequences"
            | "pg_settings"
            | "pg_tables"
            | "pg_indexes"
            | "pg_policies"
    )
}

/// PostgreSQL derives a name for result columns without an explicit alias
/// (FigureColname in the server): function calls are named after the function
/// and SQL value functions after their keyword. Clients read columns by these
/// names, e.g. knex reads rows[0].version().unwrap_or_default() from `select version()`.
/// Casts, CASE, COLLATE and subscripts pass through the name of the
/// expression they wrap, and a field selection is named after the field. Only
/// when the wrapped expression has no name is a cast named after its outermost
/// target type and a CASE `case`, so `1::int::text` is named `text`.
fn derived_column_name(node: Option<NodeRef<'_>>) -> Option<ColumnName> {
    expression_name(node).or_else(|| cast_or_case_name(node).map(ColumnName::Known))
}

/// The name that PostgreSQL derives for a result column without an alias.
enum ColumnName {
    Known(String),
    /// The name of the first column of a scalar subquery whose leftmost
    /// SELECT has a `*` or `t.*` target. PostgreSQL expands the star before
    /// it names the subquery. The translator does not know the columns of
    /// the star, so the binding of the query gives the name
    /// (`Dialect::result_column_name_from_subquery`).
    OfStarSubquery,
}

fn expression_name(node: Option<NodeRef<'_>>) -> Option<ColumnName> {
    let name = match node {
        Some(NodeRef::FuncCall(func_call)) => {
            return last_string(func_call.funcname()).map(ColumnName::Known)
        }
        Some(NodeRef::ColumnRef(col_ref)) => {
            return last_string(col_ref.fields()).map(ColumnName::Known)
        }
        Some(NodeRef::TypeCast(type_cast)) => return expression_name(Some(type_cast.arg()?)),
        Some(NodeRef::CaseExpr(case_expr)) => return expression_name(Some(case_expr.defresult()?)),
        Some(NodeRef::CollateClause(collate)) => return expression_name(Some(collate.arg()?)),
        Some(NodeRef::AIndirection(indirection)) => {
            return last_string(indirection.indirection())
                .map(ColumnName::Known)
                .or_else(|| expression_name(Some(indirection.arg()?)))
        }
        Some(NodeRef::SubLink(sub_link)) => return sub_link_name(sub_link),
        Some(NodeRef::AArrayExpr(_)) => "array",
        Some(NodeRef::CoalesceExpr(_)) => "coalesce",
        Some(NodeRef::MinMaxExpr(min_max)) => {
            use pg_ast::MinMaxOp;
            match min_max.op() {
                MinMaxOp::IsGreatest => "greatest",
                MinMaxOp::IsLeast => "least",
            }
        }
        Some(NodeRef::AExpr(a_expr)) if a_expr.kind() == pg_ast::AExprKind::AexprNullif => "nullif",
        Some(NodeRef::SqlvalueFunction(svf)) => {
            use pg_ast::SqlValueFunctionOp as Op;
            match svf.op() {
                Op::SvfopCurrentDate => "current_date",
                Op::SvfopCurrentTime | Op::SvfopCurrentTimeN => "current_time",
                Op::SvfopCurrentTimestamp | Op::SvfopCurrentTimestampN => "current_timestamp",
                Op::SvfopLocaltime | Op::SvfopLocaltimeN => "localtime",
                Op::SvfopLocaltimestamp | Op::SvfopLocaltimestampN => "localtimestamp",
                Op::SvfopCurrentRole => "current_role",
                Op::SvfopCurrentUser => "current_user",
                Op::SvfopUser => "user",
                Op::SvfopSessionUser => "session_user",
                Op::SvfopCurrentCatalog => "current_catalog",
                Op::SvfopCurrentSchema => "current_schema",
            }
        }
        _ => return None,
    };
    Some(ColumnName::Known(name.to_string()))
}

/// The name of a subquery in an expression, as PostgreSQL's
/// FigureColnameInternal() gives it: `exists` for EXISTS, `array` for
/// ARRAY(SELECT ...), and for a scalar subquery the name of the column that
/// the subquery gives, which is `?column?` when the column has no name. When
/// a `*` gives the column, only the binding of the query knows its name. A
/// subquery that compares values, as IN does, has no name.
fn sub_link_name(sub_link: View<'_, SubLink>) -> Option<ColumnName> {
    use pg_ast::SubLinkType;
    match sub_link.sub_link_type() {
        SubLinkType::ExistsSublink => Some(ColumnName::Known("exists".to_string())),
        SubLinkType::ArraySublink => Some(ColumnName::Known("array".to_string())),
        SubLinkType::ExprSublink => {
            let NodeRef::SelectStmt(select) = sub_link.subselect()? else {
                return None;
            };
            // A set operation names its columns after its leftmost SELECT.
            let mut leftmost: View<'_, SelectStmt> = select;
            while is_set_operation(leftmost) {
                leftmost = leftmost.larg()?;
            }
            // VALUES names its columns column1, column2, and so on.
            if leftmost.target_list().is_empty() && !leftmost.values_lists().is_empty() {
                return Some(ColumnName::Known("column1".to_string()));
            }
            let Some(NodeRef::ResTarget(target)) = leftmost.target_list().first()? else {
                return None;
            };
            if !target.name().unwrap_or_default().is_empty() {
                return Some(ColumnName::Known(
                    target.name().unwrap_or_default().to_string(),
                ));
            }
            let value = target.val()?;
            let is_star = match Some(value) {
                Some(NodeRef::AStar(_)) => true,
                Some(NodeRef::ColumnRef(col_ref)) => col_ref
                    .fields()
                    .last()
                    .is_some_and(|f| matches!(f, Some(NodeRef::AStar(_)))),
                _ => false,
            };
            if is_star {
                return Some(ColumnName::OfStarSubquery);
            }
            Some(
                derived_column_name(Some(value))
                    .unwrap_or_else(|| ColumnName::Known("?column?".to_string())),
            )
        }
        _ => None,
    }
}

fn cast_or_case_name(node: Option<NodeRef<'_>>) -> Option<String> {
    match node {
        Some(NodeRef::TypeCast(type_cast)) => last_string(type_cast.type_name()?.names()),
        Some(NodeRef::CaseExpr(_)) => Some("case".to_string()),
        Some(NodeRef::CollateClause(collate)) => cast_or_case_name(Some(collate.arg()?)),
        Some(NodeRef::AIndirection(indirection)) => cast_or_case_name(Some(indirection.arg()?)),
        _ => None,
    }
}

fn reject_duplicate_columns<'a>(
    names: impl IntoIterator<Item = &'a str>,
    what: &str,
    sqlstate: &'static str,
) -> Result<(), ParseError> {
    let mut seen = std::collections::HashSet::new();
    for name in names {
        if !seen.insert(name.to_string()) {
            return Err(ParseError::sqlstate(
                sqlstate,
                format!("column \"{name}\" specified more than once in {what}"),
            ));
        }
    }
    Ok(())
}

fn is_bare_star(node: Option<NodeRef<'_>>) -> bool {
    let Some(NodeRef::ResTarget(res_target)) = node else {
        return false;
    };
    match res_target.val() {
        Some(NodeRef::AStar(_)) => true,
        Some(NodeRef::ColumnRef(col_ref)) => {
            col_ref.fields().len() == 1
                && matches!(col_ref.fields().first(), Some(Some(NodeRef::AStar(_))))
        }
        _ => false,
    }
}

/// Whether `node` is a `qualifier.*` RETURNING target whose qualifier, read
/// from the table name outwards, is a non-empty prefix of `target_qualifiers`.
fn is_star_qualified_by(node: Option<NodeRef<'_>>, target_qualifiers: &[&str]) -> bool {
    let Some(NodeRef::ResTarget(res_target)) = node else {
        return false;
    };
    let Some(NodeRef::ColumnRef(col_ref)) = res_target.val() else {
        return false;
    };
    let fields: Vec<_> = col_ref.fields().iter().collect();
    let Some((last, qualifier)) = fields.split_last() else {
        return false;
    };
    if !matches!(last, Some(NodeRef::AStar(_)))
        || qualifier.is_empty()
        || qualifier.len() > target_qualifiers.len()
    {
        return false;
    }
    qualifier
        .iter()
        .rev()
        .zip(target_qualifiers)
        .all(|(field, expected)| matches!(field, Some(NodeRef::String(s)) if s.sval() == *expected))
}

/// The error for `qualifier.*` in RETURNING that does not name the target.
/// When `from_clause`, the FROM clause of an UPDATE, is not empty, it is
/// 0A000, because core returns only the target row and the star can name an
/// entry of FROM. Otherwise it is the error of PostgreSQL. None when the node
/// is not such a star, or when only the schema that the target resolves to
/// decides it, which the translator does not know.
fn star_qualified_by_other_table(
    node: Option<NodeRef<'_>>,
    target: View<'_, RangeVar>,
    from_clause: ListRef<'_>,
) -> Option<ParseError> {
    let Some(NodeRef::ResTarget(res_target)) = node else {
        return None;
    };
    let Some(NodeRef::ColumnRef(col_ref)) = res_target.val() else {
        return None;
    };
    let fields: Vec<_> = col_ref.fields().iter().collect();
    let (last, qualifier) = fields.split_last()?;
    if !matches!(last, Some(NodeRef::AStar(_))) {
        return None;
    }
    if !from_clause.is_empty() {
        // FIXME(pg-update-from-returning): core keeps only the target row for RETURNING,
        // not the joined FROM rows.
        return Some(ParseError::not_supported(
            "RETURNING a column of a table of FROM in UPDATE",
        ));
    }
    let names = qualifier
        .iter()
        .map(|field| match field {
            Some(NodeRef::String(s)) => Some(s.sval()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let (table, schema_qualified) = match names.as_slice() {
        [table] => (*table, false),
        [_, table] => (*table, true),
        _ => return None,
    };
    if table != target.relname().unwrap_or_default() {
        return Some(ParseError::sqlstate(
            ERRCODE_UNDEFINED_TABLE,
            format!("missing FROM-clause entry for table \"{table}\""),
        ));
    }
    let aliased = target
        .alias()
        .is_some_and(|alias| !alias.aliasname().unwrap_or_default().is_empty());
    if schema_qualified && !aliased && target.schemaname().unwrap_or_default().is_empty() {
        return None;
    }
    Some(ParseError::sqlstate(
        ERRCODE_UNDEFINED_TABLE,
        format!("invalid reference to FROM-clause entry for table \"{table}\""),
    ))
}

/// The error of PostgreSQL for a LATERAL item in the FROM clause of an UPDATE
/// that reads a column of the target table. The target is in scope in such an
/// item, also in its subqueries, but PostgreSQL does not let the item read it.
/// A function item counts as LATERAL, as in PostgreSQL. A FROM item that is
/// not LATERAL cannot see the target at all, also not in a LATERAL item inside
/// it, and the engine reports that. None when no LATERAL item names the target
/// as the table of a column, or when some FROM item has the name of the target
/// too, because then the name can be a reference to that item.
fn lateral_reference_to_update_target(
    from_clause: ListRef<'_>,
    target: View<'_, RangeVar>,
) -> Option<ParseError> {
    let refname = target
        .alias()
        .map(|alias| alias.aliasname().unwrap_or_default())
        .filter(|alias| !alias.is_empty())
        .unwrap_or_else(|| target.relname().unwrap_or_default());
    let target_names = [refname, target.relname().unwrap_or_default()];
    let from_nodes = from_clause
        .iter()
        .flatten()
        .flat_map(NodeRef::descendants)
        .collect::<Vec<_>>();
    if from_nodes
        .iter()
        .flat_map(range_names)
        .any(|name| target_names.contains(&name))
    {
        return None;
    }
    let mut lateral_items = Vec::new();
    for item in from_clause {
        collect_lateral_items(item, &mut lateral_items);
    }
    let reads_target = lateral_items
        .into_iter()
        .flatten()
        .flat_map(NodeRef::descendants)
        .filter_map(|node| column_qualifier(&node))
        .any(|qualifier| target_names.contains(&qualifier));
    reads_target.then(|| {
        ParseError::sqlstate(
            ERRCODE_INVALID_COLUMN_REFERENCE,
            format!("invalid reference to FROM-clause entry for table \"{refname}\""),
        )
    })
}

/// The LATERAL items and the function items of FROM item `item`: the item
/// itself, or the items that its joins combine. Not the items inside a
/// subquery, which have their own FROM clause.
fn collect_lateral_items<'a>(item: Option<NodeRef<'a>>, out: &mut Vec<Option<NodeRef<'a>>>) {
    match item {
        Some(NodeRef::RangeSubselect(subselect)) if subselect.lateral() => out.push(item),
        Some(NodeRef::RangeFunction(_)) => out.push(item),
        Some(NodeRef::JoinExpr(join)) => {
            for side in [join.larg(), join.rarg()].into_iter().flatten() {
                collect_lateral_items(Some(side), out);
            }
        }
        _ => {}
    }
}

/// Refuses a recursive CTE term that PostgreSQL accepts but core runs differently.
fn check_engine_runs_recursive_term(cte: View<'_, CommonTableExpr>) -> Result<(), ParseError> {
    let union_and_term = match cte.ctequery() {
        Some(NodeRef::SelectStmt(union)) => union.rarg().map(|term| (union, term)),
        _ => None,
    };
    let Some((union, recursive_term)) = union_and_term else {
        return Err(ParseError::internal_error(
            "a recursive query has no recursive term",
        ));
    };
    // FIXME(pg-recursive-union): core runs the term once per row, not per iteration over a
    // working table. A working table that the term scans replaces this.
    //
    // DISTINCT once per row misses the duplicates between rows. UNION removes them, so
    // `SELECT 1 UNION SELECT DISTINCT n + 1 FROM r` works. UNION ALL keeps them. DISTINCT ON,
    // which has key nodes, picks one row of the iteration.
    let distinct = recursive_term.distinct_clause();
    let refuses_distinct =
        !distinct.is_empty() && (union.all() || distinct.iter().any(|key| key.is_some()));
    let refused = if is_set_operation(recursive_term) {
        Some("a recursive term that is a set operation")
    } else if has_own_select_clauses(recursive_term) {
        Some("ORDER BY, LIMIT, OFFSET or WITH in the recursive term of a recursive query")
    } else if refuses_distinct {
        Some("DISTINCT in the recursive term of a recursive query")
    } else if !recursive_term
        .from_clause()
        .iter()
        .any(|item| names_table_in_from(item, cte.ctename().unwrap_or_default()))
    {
        Some("a recursive reference in a subquery of the recursive term")
    } else {
        None
    };
    match refused {
        Some(what) => Err(ParseError::not_supported(what)),
        None => Ok(()),
    }
}

/// Whether a FROM item is the unqualified table `name`, or a join that contains it.
fn names_table_in_from(item: Option<NodeRef<'_>>, name: &str) -> bool {
    match item {
        Some(NodeRef::RangeVar(table)) => {
            table.schemaname().unwrap_or_default().is_empty()
                && table.relname().unwrap_or_default() == name
        }
        Some(NodeRef::JoinExpr(join)) => [join.larg(), join.rarg()]
            .into_iter()
            .any(|side| names_table_in_from(side, name)),
        _ => false,
    }
}

/// The names that a FROM item, a join or a CTE gives to its rows. For a
/// table, the name of the table too, also when the table has an alias.
fn range_names<'a>(node: &NodeRef<'a>) -> Vec<&'a str> {
    let alias = |alias: Option<View<'a, Alias>>| {
        alias
            .iter()
            .map(|alias| alias.aliasname().unwrap_or_default())
            .collect()
    };
    match node {
        NodeRef::RangeVar(table) => {
            let mut names: Vec<_> = alias(table.alias());
            names.push(table.relname().unwrap_or_default());
            names
        }
        NodeRef::RangeSubselect(item) => alias(item.alias()),
        NodeRef::RangeFunction(item) => alias(item.alias()),
        NodeRef::JoinExpr(join) => alias(join.alias()),
        NodeRef::CommonTableExpr(cte) => vec![cte.ctename().unwrap_or_default()],
        _ => Vec::new(),
    }
}

/// Whether `node` has a column reference `old.x` or `new.x` that PostgreSQL 18
/// reads as the old or new row, which is when the target is not itself named
/// `old` or `new`.
fn names_old_or_new_row(node: Option<NodeRef<'_>>, target_qualifiers: &[&str]) -> bool {
    let Some(node) = node else {
        return false;
    };
    node.descendants().any(|node| {
        matches!(column_qualifier(&node), Some(qualifier @ ("old" | "new"))
            if !target_qualifiers.contains(&qualifier))
    })
}

/// The table name of a column reference `table.column`.
fn column_qualifier<'a>(node: &NodeRef<'a>) -> Option<&'a str> {
    let NodeRef::ColumnRef(column_ref) = node else {
        return None;
    };
    let items: Vec<_> = column_ref.fields().iter().collect();
    let [qualifier, _] = items.as_slice() else {
        return None;
    };
    match qualifier {
        Some(NodeRef::String(name)) => Some(name.sval()),
        _ => None,
    }
}

fn last_string(names: ListRef<'_>) -> Option<String> {
    names
        .iter()
        .filter_map(|n| match n {
            Some(NodeRef::String(s)) => Some(s.sval().to_string()),
            _ => None,
        })
        .next_back()
}

/// Extract a string value from a DefElem's arg.
fn def_elem_string_val(def: View<'_, DefElem>) -> Option<String> {
    let arg = def.arg()?;
    match Some(arg) {
        Some(NodeRef::String(s)) => Some(s.sval().to_string()),
        _ => None,
    }
}

/// Internal DDL plan for FK constraints — used during CREATE TABLE translation.
struct PgForeignKey {
    name: Option<String>,
    ref_table: String,
    ref_columns: Vec<String>,
    on_delete: Option<String>,
    on_update: Option<String>,
}

/// The name of the superuser that PostgreSQL creates with every database
/// cluster. In turso it is the built-in superuser role, which every
/// connection starts as.
pub const BOOTSTRAP_SUPERUSER_NAME: &str = "postgres";

fn translate_create_role(stmt: View<'_, CreateRoleStmt>) -> Result<ast::Stmt, ParseError> {
    use pg_ast::RoleStmtType;

    match stmt.stmt_type() {
        RoleStmtType::RolestmtRole => {}
        RoleStmtType::RolestmtUser => return Err(ParseError::not_supported("CREATE USER")),
        RoleStmtType::RolestmtGroup => {
            return Err(
                ParseError::not_supported("CREATE GROUP").with_hint("Use CREATE ROLE instead.")
            )
        }
    }
    let mut options = ast::RoleOptions::default();
    let mut seen = std::collections::HashSet::new();
    for option in stmt.options() {
        let Some(NodeRef::DefElem(elem)) = option else {
            return Err(ParseError::internal_error(
                "CREATE ROLE: invalid role option".to_string(),
            ));
        };
        if !seen.insert(elem.defname().unwrap_or_default()) {
            return Err(ParseError::conflicting_options());
        }
        match elem.defname().unwrap_or_default() {
            "inherit" => options.inherit = extract_def_elem_bool(elem),
            "bypassrls" => options.bypassrls = extract_def_elem_bool(elem),
            // A role cannot log in unless it is the built-in superuser, so
            // NOLOGIN changes nothing.
            "canlogin" if !extract_def_elem_bool(elem) => {}
            _ => {
                return Err(ParseError::not_supported(format!(
                    "CREATE ROLE option {}",
                    role_option_keyword(elem)
                )))
            }
        }
    }
    if stmt.role().unwrap_or_default().starts_with("pg_") {
        return Err(ParseError::sqlstate(
            ERRCODE_RESERVED_NAME,
            format!(
                "role name \"{}\" is reserved",
                stmt.role().unwrap_or_default()
            ),
        ));
    }
    if stmt.role() == Some(BOOTSTRAP_SUPERUSER_NAME) {
        return Err(ParseError::sqlstate(
            ERRCODE_DUPLICATE_OBJECT,
            format!("role \"{BOOTSTRAP_SUPERUSER_NAME}\" already exists"),
        ));
    }
    Ok(ast::Stmt::CreateRole {
        role_name: stmt.role().unwrap_or_default().to_string(),
        options,
    })
}

/// `GRANT role TO role` or `REVOKE role FROM role`. A membership is stored
/// without options, so the options of the statement, `GRANTED BY` and
/// `CASCADE` are refused rather than ignored.
fn translate_grant_role(stmt: View<'_, GrantRoleStmt>) -> Result<ast::Stmt, ParseError> {
    use pg_ast::DropBehavior;

    let statement = if stmt.is_grant() { "GRANT" } else { "REVOKE" };
    // GRANT gives options as `WITH ADMIN OPTION`, `WITH INHERIT TRUE` or
    // `WITH SET FALSE`. REVOKE takes one away as `ADMIN OPTION FOR`.
    if let Some(option) = stmt.opt().first() {
        let Some(NodeRef::DefElem(elem)) = option else {
            return Err(ParseError::internal_error(format!(
                "{statement}: unexpected role membership option"
            )));
        };
        let option = elem.defname().unwrap_or_default().to_uppercase();
        return Err(ParseError::not_supported(
            match (stmt.is_grant(), option.as_str()) {
                (true, "ADMIN") => "GRANT ... WITH ADMIN OPTION".to_string(),
                (true, _) => format!("GRANT ... WITH {option}"),
                (false, _) => format!("REVOKE {option} OPTION FOR"),
            },
        ));
    }
    if stmt.grantor().is_some() {
        return Err(ParseError::not_supported(format!(
            "{statement} ... GRANTED BY"
        )));
    }
    if stmt.behavior() == DropBehavior::DropCascade {
        return Err(ParseError::not_supported(
            "REVOKE of role membership with CASCADE",
        ));
    }
    let roles = stmt
        .granted_roles()
        .iter()
        .map(|role| {
            let Some(NodeRef::AccessPriv(role)) = role else {
                return Err(ParseError::internal_error(format!(
                    "{statement}: unexpected role node"
                )));
            };
            // The grammar takes roles in the same list as privileges, which
            // may name columns.
            if role.priv_name().unwrap_or_default().is_empty() || !role.cols().is_empty() {
                return Err(ParseError::sqlstate(
                    ERRCODE_INVALID_GRANT_OPERATION,
                    "column names cannot be included in GRANT/REVOKE ROLE".to_string(),
                ));
            }
            Ok(role.priv_name().unwrap_or_default().to_string())
        })
        .collect::<Result<_, _>>()?;
    Ok(ast::Stmt::Grant(ast::Grant {
        revoke: !stmt.is_grant(),
        objects: ast::GrantObjects::Roles(roles),
        grantees: role_list(stmt.grantee_roles(), statement)?,
    }))
}

/// The keyword that a CREATE ROLE option is written with, such as `NOLOGIN`
/// for the option PostgreSQL's parser names `canlogin` with value false.
fn role_option_keyword(elem: View<'_, DefElem>) -> String {
    let keyword = match elem.defname().unwrap_or_default() {
        "superuser" => "SUPERUSER",
        "createrole" => "CREATEROLE",
        "isreplication" => "REPLICATION",
        "createdb" => "CREATEDB",
        "canlogin" => "LOGIN",
        "inherit" => "INHERIT",
        "bypassrls" => "BYPASSRLS",
        "password" => return "PASSWORD".to_string(),
        "connectionlimit" => return "CONNECTION LIMIT".to_string(),
        "validUntil" => return "VALID UNTIL".to_string(),
        "sysid" => return "SYSID".to_string(),
        "rolemembers" => return "ROLE".to_string(),
        "adminmembers" => return "ADMIN".to_string(),
        "addroleto" => return "IN ROLE".to_string(),
        other => return other.to_uppercase(),
    };
    if extract_def_elem_bool(elem) {
        keyword.to_string()
    } else {
        format!("NO{keyword}")
    }
}

/// `DROP POLICY name ON table`. A policy has no schema of its own; its name
/// list is the table's name followed by the policy's.
fn translate_drop_policy(drop: View<'_, DropStmt>) -> Result<ast::Stmt, ParseError> {
    if drop.behavior() == pg_ast::DropBehavior::DropCascade {
        return Err(ParseError::not_supported("DROP POLICY ... CASCADE")
            .with_hint("Remove CASCADE; nothing depends on a policy."));
    }
    let items: Vec<_> = drop.objects().iter().collect();
    let [object] = items.as_slice() else {
        return Err(ParseError::internal_error("DROP POLICY: invalid name"));
    };
    let Some(NodeRef::List(list)) = object else {
        return Err(ParseError::internal_error("DROP POLICY: invalid name"));
    };
    let names = extract_key_columns(list.items())?;
    let (tbl_name, policy_name) = match names.as_slice() {
        [table, policy] => (
            ast::QualifiedName::single(exact_name(table.clone())),
            policy,
        ),
        [schema, table, policy] => (
            ast::QualifiedName::fullname(
                exact_name(schema_qualifier(schema)?),
                exact_name(table.clone()),
            ),
            policy,
        ),
        _ => {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "DROP POLICY: invalid name",
            ))
        }
    };
    Ok(ast::Stmt::DropPolicy {
        if_exists: drop.missing_ok(),
        policy_name: ast::Name::exact(policy_name.clone()),
        tbl_name,
    })
}

/// The roles of a role list, such as a policy's TO clause, which
/// `statement` names in its errors.
fn role_list(roles: ListRef<'_>, statement: &str) -> Result<Vec<ast::Grantee>, ParseError> {
    use pg_ast::RoleSpecType;

    roles
        .iter()
        .map(|role| {
            let Some(NodeRef::RoleSpec(spec)) = role else {
                return Err(ParseError::internal_error(format!(
                    "{statement}: unexpected role node"
                )));
            };
            match spec.roletype() {
                RoleSpecType::RolespecPublic => Ok(ast::Grantee::Public),
                RoleSpecType::RolespecCurrentRole | RoleSpecType::RolespecCurrentUser => {
                    Ok(ast::Grantee::Role(ast::RoleSpec::CurrentRole))
                }
                RoleSpecType::RolespecSessionUser => {
                    Ok(ast::Grantee::Role(ast::RoleSpec::SessionUser))
                }
                RoleSpecType::RolespecCstring => Ok(ast::Grantee::Role(ast::RoleSpec::Name(
                    spec.rolename().unwrap_or_default().to_string(),
                ))),
            }
        })
        .collect()
}

/// Writes a hex (`0x`), octal (`0o`) or binary (`0b`) integer literal in
/// decimal digits. Turso's numeric literal parser reads only decimal and hex
/// text, and reads hex the SQLite way, so a value above i64 wraps around.
/// Strip digit separators before deciding whether a value fits in an integer.
fn decimal_literal(literal: &str) -> String {
    let literal = literal.replace('_', "");
    let (sign, unsigned) = match literal.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", literal.as_str()),
    };
    let radix = match unsigned.get(..2) {
        Some("0x" | "0X") => 16,
        Some("0o" | "0O") => 8,
        Some("0b" | "0B") => 2,
        _ => return literal,
    };
    // Decimal digits, least significant first. A literal can be longer than
    // any integer type, so the digits are converted one at a time.
    let mut decimal = vec![0u32];
    for c in unsigned[2..].chars() {
        let mut carry = c.to_digit(radix).expect("the parser checked each digit");
        for digit in decimal.iter_mut() {
            let value = *digit * radix + carry;
            *digit = value % 10;
            carry = value / 10;
        }
        while carry > 0 {
            decimal.push(carry % 10);
            carry /= 10;
        }
    }
    let digits: String = decimal
        .iter()
        .rev()
        .map(|d| char::from_digit(*d, 10).unwrap())
        .collect();
    format!("{sign}{digits}")
}

/// Extract an integer value from a DefElem's arg node.
fn extract_def_elem_int(elem: View<'_, DefElem>) -> Option<i64> {
    match elem.arg() {
        Some(NodeRef::Integer(i)) => Some(i.ival() as i64),
        Some(NodeRef::Float(f)) => decimal_literal(f.fval()).parse::<i64>().ok(),
        _ => None,
    }
}

fn extract_def_elem_bool(elem: View<'_, DefElem>) -> bool {
    match elem.arg() {
        Some(NodeRef::Boolean(b)) => b.boolval(),
        Some(NodeRef::Integer(i)) => i.ival() != 0,
        _ => false,
    }
}

/// Check the generated columns among `table_elts`, which declares every column of the table
/// when `has_all_columns` is set, in a table that already has `existing_generated_columns`.
fn validate_generated_columns<'a>(
    table_elts: impl IntoIterator<Item = Option<NodeRef<'a>>> + Copy,
    relation: View<'a, RangeVar>,
    has_all_columns: bool,
    existing_generated_columns: &'a [String],
) -> Result<(), ParseError> {
    use pg_ast::ConstrType;

    let constraints_of = |col: View<'a, ColumnDef>| {
        col.constraints()
            .iter()
            .filter_map(|c| match c {
                Some(NodeRef::Constraint(c)) => Some(c),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let is_generated = |c: View<'_, Constraint>| c.contype() == ConstrType::ConstrGenerated;
    let table_name = bare_table_name(relation.relname().unwrap_or_default());
    let mut table = GenerationTable {
        schema_name: if table_name != relation.relname().unwrap_or_default()
            || relation.schemaname().unwrap_or_default().is_empty()
        {
            None
        } else {
            Some(relation.schemaname().unwrap_or_default())
        },
        table_name,
        columns: Vec::new(),
        has_all_columns,
        generated_columns: existing_generated_columns
            .iter()
            .map(String::as_str)
            .collect(),
    };
    let mut table_foreign_keys = Vec::new();
    for elt in table_elts {
        match elt {
            Some(NodeRef::ColumnDef(col)) => {
                table.columns.push(col.colname().unwrap_or_default());
                if constraints_of(col).into_iter().any(is_generated) {
                    table
                        .generated_columns
                        .push(col.colname().unwrap_or_default());
                }
            }
            Some(NodeRef::Constraint(c)) => {
                if c.contype() == ConstrType::ConstrForeign {
                    table_foreign_keys.push(c);
                }
            }
            _ => table.has_all_columns = false,
        }
    }
    for elt in table_elts {
        let Some(NodeRef::ColumnDef(col)) = elt else {
            continue;
        };
        let constraints = constraints_of(col);
        let mut generation_clauses = constraints.iter().filter(|c| is_generated(**c));
        let Some(generated) = generation_clauses.next() else {
            continue;
        };
        if generation_clauses.next().is_some() {
            return Err(ParseError::sqlstate(
                ERRCODE_SYNTAX_ERROR,
                format!(
                    "multiple generation clauses specified for column \"{}\" of table \"{}\"",
                    col.colname().unwrap_or_default(),
                    table.table_name
                ),
            ));
        }
        if let Some(expr) = generated.raw_expr() {
            validate_generation_expression(Some(expr), &table)?;
        }
        for &constraint in &constraints {
            if constraint.contype() == ConstrType::ConstrForeign {
                reject_foreign_key_actions_on_generated_column(constraint)?;
            }
        }
    }
    for &fk in &table_foreign_keys {
        let columns = extract_key_columns(fk.fk_attrs())?;
        if columns
            .iter()
            .any(|c| table.generated_columns.contains(&c.as_str()))
        {
            reject_foreign_key_actions_on_generated_column(fk)?;
        }
    }
    Ok(())
}

/// The table whose generation expressions are being checked.
struct GenerationTable<'a> {
    /// `None` when the schema is not known from the statement.
    schema_name: Option<&'a str>,
    table_name: &'a str,
    columns: Vec<&'a str>,
    has_all_columns: bool,
    generated_columns: Vec<&'a str>,
}

/// Refuses a subquery, a parameter, a window function or a non-plain column in a generation
/// expression. The typer checks the rest against pg_proc.
fn validate_generation_expression(
    expr: Option<NodeRef<'_>>,
    table: &GenerationTable<'_>,
) -> Result<(), ParseError> {
    let error = |sqlstate: &'static str, message: String| ParseError::sqlstate(sqlstate, message);
    let Some(root) = expr else {
        return Ok(());
    };
    for node in root.descendants() {
        if let NodeRef::ColumnRef(column) = node {
            validate_column_reference(column, table)?;
        }
    }
    for node in root.descendants() {
        match node {
            NodeRef::SubLink(_) => {
                return Err(error(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "cannot use subquery in column generation expression".to_string(),
                ));
            }
            NodeRef::ParamRef(param) => {
                return Err(error(
                    ERRCODE_UNDEFINED_PARAMETER,
                    format!("there is no parameter ${}", param.number()),
                ));
            }
            NodeRef::FuncCall(call) if call.over().is_some() => {
                return Err(error(
                    ERRCODE_WINDOWING_ERROR,
                    "window functions are not allowed in column generation expressions".to_string(),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_column_reference(
    column: View<'_, ColumnRef>,
    table: &GenerationTable<'_>,
) -> Result<(), ParseError> {
    let error = |sqlstate: &'static str, message: String| ParseError::sqlstate(sqlstate, message);
    let names: Vec<&str> = column
        .fields()
        .iter()
        .filter_map(|f| match f {
            Some(NodeRef::String(s)) => Some(s.sval()),
            _ => None,
        })
        .collect();
    let Some((&name, qualifiers)) = names.split_last() else {
        return Ok(());
    };
    validate_column_qualifiers(qualifiers, table)?;
    if is_system_column(name) {
        return Err(error(
            ERRCODE_INVALID_COLUMN_REFERENCE,
            format!("cannot use system column \"{name}\" in column generation expression"),
        ));
    }
    if table.has_all_columns && !table.columns.contains(&name) {
        // PostgreSQL's transformColumnRef reads a name alone as a column, and else as the row
        // of the table of that name: `(k).a` names column a of table k. The frontend refuses a
        // reference to the row with 0A000.
        if qualifiers.is_empty() && name == table.table_name {
            return Ok(());
        }
        return Err(error(
            ERRCODE_UNDEFINED_COLUMN,
            format!("column \"{name}\" does not exist"),
        ));
    }
    if table.generated_columns.contains(&name) {
        return Err(error(
            ERRCODE_INVALID_OBJECT_DEFINITION,
            format!("cannot use generated column \"{name}\" in column generation expression"),
        ));
    }
    Ok(())
}

/// Check the `table` or `schema.table` that qualifies a column of a generation expression.
fn validate_column_qualifiers(
    qualifiers: &[&str],
    table: &GenerationTable<'_>,
) -> Result<(), ParseError> {
    let (schema, qualifying_table) = match qualifiers {
        [] => return Ok(()),
        [qualifying_table] => (None, *qualifying_table),
        [schema, qualifying_table] => (Some(*schema), *qualifying_table),
        _ => return Err(ParseError::not_supported("a cross-database reference")),
    };
    if qualifying_table != table.table_name {
        return Err(ParseError::sqlstate(
            ERRCODE_UNDEFINED_TABLE,
            format!("missing FROM-clause entry for table \"{qualifying_table}\""),
        ));
    }
    if let (Some(schema), Some(table_schema)) = (schema, table.schema_name) {
        if schema != table_schema {
            return Err(ParseError::sqlstate(
                ERRCODE_UNDEFINED_TABLE,
                format!("invalid reference to FROM-clause entry for table \"{qualifying_table}\""),
            ));
        }
    }
    Ok(())
}

/// The constraint names of a CREATE TABLE, for the names of unnamed constraints.
#[derive(Default)]
struct ConstraintNames {
    /// The names that the statement gives to the constraints that are not
    /// NOT NULL, and the names chosen so far.
    used: std::collections::HashSet<String>,
    /// The names of the CHECK constraints so far.
    checks: std::collections::HashSet<String>,
    /// The names that the statement gives to NOT NULL constraints.
    not_null: std::collections::HashSet<String>,
}

/// Refuses `name`, the name of a new column, when it is a system column name.
fn reject_system_column_name(name: &str) -> Result<(), ParseError> {
    match is_system_column(name) {
        true => Err(ParseError::sqlstate(
            ERRCODE_DUPLICATE_COLUMN,
            format!("column name \"{name}\" conflicts with a system column name"),
        )),
        false => Ok(()),
    }
}

/// Whether `name` is a PostgreSQL system column.
pub fn is_system_column(name: &str) -> bool {
    matches!(
        name,
        "tableoid" | "ctid" | "xmin" | "xmax" | "cmin" | "cmax"
    )
}

/// Reject the foreign key actions that would write to a generated column.
fn reject_foreign_key_actions_on_generated_column(
    constraint: View<'_, Constraint>,
) -> Result<(), ParseError> {
    let error = |event: &str| {
        ParseError::sqlstate(
            ERRCODE_SYNTAX_ERROR,
            format!(
                "invalid {event} action for foreign key constraint containing generated column"
            ),
        )
    };
    if matches!(constraint.fk_upd_action(), b'c' | b'n' | b'd') {
        return Err(error("ON UPDATE"));
    }
    if matches!(constraint.fk_del_action(), b'n' | b'd') {
        return Err(error("ON DELETE"));
    }
    Ok(())
}

/// Refuses a CREATE TABLE that writes a `FOREIGN KEY` table constraint with
/// CASCADE, SET NULL or SET DEFAULT before a column whose `REFERENCES` clause
/// names the same table with RESTRICT for the same event.
///
/// FIXME(pg-triggers): PostgreSQL applies the keys of a parent row in the
/// order of their creation, and RESTRICT looks for child rows only at its
/// turn. PostgreSQL 17.12 deletes the child row of
/// `CREATE TABLE c(FOREIGN KEY (a) REFERENCES p ON DELETE CASCADE,
/// a int REFERENCES p ON DELETE RESTRICT)` when the parent row is deleted.
/// PostgresDialect checks RESTRICT before all actions, so in Turso the DELETE
/// fails. The order of the keys in the text does not change this. A queue of
/// trigger events for each statement would replace this.
fn reject_restrict_reference_after_table_foreign_key_action(
    table_elts: ListRef<'_>,
) -> Result<(), ParseError> {
    let mut table_constraints: Vec<TableForeignKeyRef<'_>> = Vec::new();
    for elt in table_elts {
        match elt {
            Some(NodeRef::Constraint(_)) => {
                if let Some(fk) = extract_table_fk_ref(elt)? {
                    table_constraints.push(fk);
                }
            }
            Some(NodeRef::ColumnDef(col)) => {
                for constraint in col.constraints() {
                    let Some(col_fk) = extract_table_fk_ref(constraint)? else {
                        continue;
                    };
                    if !table_constraints
                        .iter()
                        .any(|table_fk| table_fk.acts_before_restrict_of(&col_fk))
                    {
                        continue;
                    }

                    let table_name = bare_table_name(col_fk.parent_table);
                    let parent = if col_fk.parent_schema.is_empty() {
                        table_name.to_string()
                    } else {
                        format!("{}.{table_name}", col_fk.parent_schema)
                    };
                    return Err(ParseError::not_supported(format!(
                        "a REFERENCES clause with RESTRICT of column \"{}\" to table \"{parent}\" after a FOREIGN KEY constraint to the same table with an action",
                        col.colname().unwrap_or_default()
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The parent table and the actions of a foreign key of a CREATE TABLE.
struct TableForeignKeyRef<'a> {
    parent_schema: &'a str,
    parent_table: &'a str,
    on_delete: PgFkAction,
    on_update: PgFkAction,
}

impl TableForeignKeyRef<'_> {
    /// Whether `self` changes child rows on an event for which `later`, a key
    /// to the same table, has RESTRICT.
    fn acts_before_restrict_of(&self, later: &TableForeignKeyRef<'_>) -> bool {
        let acts_before_restrict = |first: PgFkAction, second: PgFkAction| {
            first.changes_child_rows() && matches!(second, PgFkAction::Restrict)
        };
        self.parent_schema == later.parent_schema
            && self.parent_table == later.parent_table
            && (acts_before_restrict(self.on_delete, later.on_delete)
                || acts_before_restrict(self.on_update, later.on_update))
    }
}

fn extract_table_fk_ref(
    node: Option<NodeRef<'_>>,
) -> Result<Option<TableForeignKeyRef<'_>>, ParseError> {
    use pg_ast::ConstrType;

    let Some(NodeRef::Constraint(c)) = node else {
        return Ok(None);
    };
    if c.contype() != ConstrType::ConstrForeign {
        return Ok(None);
    }
    let Some(pktable) = c.pktable() else {
        return Ok(None);
    };
    Ok(Some(TableForeignKeyRef {
        parent_schema: pktable.schemaname().unwrap_or_default(),
        parent_table: pktable.relname().unwrap_or_default(),
        on_delete: PgFkAction::parse(c.fk_del_action())?,
        on_update: PgFkAction::parse(c.fk_upd_action())?,
    }))
}

/// Extract a foreign key constraint from a PG Constraint node.
fn extract_foreign_key(constraint: View<'_, Constraint>) -> Result<PgForeignKey, ParseError> {
    let pktable = constraint
        .pktable()
        .ok_or_else(|| ParseError::internal_error("REFERENCES missing table name"))?;
    if !pktable.schemaname().unwrap_or_default().is_empty()
        && schema_qualifier(pktable.schemaname().unwrap_or_default())? != "main"
    {
        return Err(ParseError::not_supported(
            "a foreign key naming a table of a schema that was not replaced by its mangled name",
        ));
    }
    let ref_table = pktable.relname().unwrap_or_default().to_string();
    let ref_columns = extract_key_columns(constraint.pk_attrs())?;
    let on_delete = PgFkAction::parse(constraint.fk_del_action())?.to_sql();
    let on_update = PgFkAction::parse(constraint.fk_upd_action())?.to_sql();

    Ok(PgForeignKey {
        name: (!constraint.conname().unwrap_or_default().is_empty())
            .then(|| constraint.conname().unwrap_or_default().to_string()),
        ref_table,
        ref_columns,
        on_delete,
        on_update,
    })
}

/// Referential action of a PostgreSQL foreign key constraint.
/// PostgreSQL's codes: `0` / `'a'` = NO ACTION, `'r'` = RESTRICT,
/// `'c'` = CASCADE, `'n'` = SET NULL, `'d'` = SET DEFAULT.
#[derive(Clone, Copy)]
enum PgFkAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl PgFkAction {
    fn parse(action: u8) -> Result<Self, ParseError> {
        match action {
            0 | b'a' => Ok(Self::NoAction),
            b'r' => Ok(Self::Restrict),
            b'c' => Ok(Self::Cascade),
            b'n' => Ok(Self::SetNull),
            b'd' => Ok(Self::SetDefault),
            other => Err(ParseError::internal_error(format!(
                "unknown foreign key action: {}",
                char::from(other)
            ))),
        }
    }

    fn changes_child_rows(self) -> bool {
        match self {
            Self::Cascade | Self::SetNull | Self::SetDefault => true,
            Self::NoAction | Self::Restrict => false,
        }
    }

    fn to_sql(self) -> Option<String> {
        match self {
            Self::NoAction => None,
            Self::Restrict => Some("RESTRICT".into()),
            Self::Cascade => Some("CASCADE".into()),
            Self::SetNull => Some("SET NULL".into()),
            Self::SetDefault => Some("SET DEFAULT".into()),
        }
    }
}

/// Represents a parsed SET statement from the PostgreSQL protocol.
pub struct PgSetStmt {
    pub name: String,
    pub to: PgSetTo,
    pub is_local: bool,
}

/// What a SET statement sets its parameter to.
pub enum PgSetTo {
    Values(Vec<PgSetValue>),
    /// RESET and SET ... TO DEFAULT.
    Default,
    /// SET ... FROM CURRENT, which keeps the current value.
    Current,
}

#[derive(Clone)]
pub enum PgSetValue {
    Identifier(String),
    StringLiteral(String),
    Number(String),
    Bool(bool),
    RawSql(String),
    Null,
}

impl PgSetValue {
    fn from_node(node: Option<NodeRef<'_>>) -> Option<Self> {
        use pg_ast::view::a_const::Val;

        match node {
            Some(NodeRef::Integer(i)) => Some(Self::Number(i.ival().to_string())),
            Some(NodeRef::Float(f)) => Some(Self::Number(f.fval().to_string())),
            Some(NodeRef::String(s)) => Some(Self::Identifier(s.sval().to_string())),
            Some(NodeRef::AConst(a_const)) => {
                if a_const.isnull() {
                    return Some(Self::Null);
                }

                match a_const.val()? {
                    Val::Ival(i) => Some(Self::Number(i.to_string())),
                    Val::Fval(f) => Some(Self::Number(f.to_string())),
                    Val::Sval(s) => Some(Self::StringLiteral(s.to_string())),
                    Val::Boolval(b) => Some(Self::Bool(b)),
                    Val::Bsval(_) => deparse_default_expr(node).map(Self::RawSql),
                }
            }
            _ => deparse_default_expr(node).map(Self::RawSql),
        }
    }

    pub fn to_sql_string(&self) -> String {
        match self {
            PgSetValue::Identifier(value) => value.clone(),
            PgSetValue::StringLiteral(value) => format!("'{}'", value.replace('\'', "''")),
            PgSetValue::Number(value) => value.clone(),
            PgSetValue::Bool(value) => {
                if *value {
                    "1".to_string()
                } else {
                    "0".to_string()
                }
            }
            PgSetValue::Null => "NULL".to_string(),
            PgSetValue::RawSql(value) => value.clone(),
        }
    }

    pub fn as_search_path_name(&self) -> Option<&str> {
        match self {
            PgSetValue::Identifier(value) => Some(value),
            PgSetValue::StringLiteral(value) => Some(value),
            _ => None,
        }
    }
}

/// Extracted SHOW statement: `SHOW name`
pub struct PgShowStmt {
    pub name: String,
}

/// Whether a parsed statement is one PostgreSQL still accepts inside an
/// aborted transaction block: COMMIT/END, ROLLBACK/ABORT, or ROLLBACK TO
/// SAVEPOINT (`IsTransactionExitStmt` in PostgreSQL's postgres.c).
/// PostgreSQL's list also has PREPARE TRANSACTION; it is left out here
/// deliberately while two-phase commit is unsupported.
pub fn is_tx_exit_stmt(parse_result: &ParseResult) -> bool {
    use pg_ast::TransactionStmtKind;

    let Some(NodeRef::TransactionStmt(txn)) = crate::first_statement(parse_result) else {
        return false;
    };
    matches!(
        txn.kind(),
        TransactionStmtKind::TransStmtCommit
            | TransactionStmtKind::TransStmtRollback
            | TransactionStmtKind::TransStmtRollbackTo
    )
}

/// Try to extract a SET, SET ... TO DEFAULT, SET ... FROM CURRENT or RESET
/// statement of one parameter from a PG parse result.
/// Returns None if the statement is not one of those.
pub fn try_extract_set(parse_result: &ParseResult) -> Option<PgSetStmt> {
    use pg_ast::VariableSetKind;

    let Some(NodeRef::VariableSetStmt(set_stmt)) = crate::first_statement(parse_result) else {
        return None;
    };

    let to = match set_stmt.kind() {
        VariableSetKind::VarSetValue => PgSetTo::Values(
            set_stmt
                .args()
                .iter()
                .map(PgSetValue::from_node)
                .collect::<Option<Vec<_>>>()?,
        ),
        VariableSetKind::VarSetDefault | VariableSetKind::VarReset => PgSetTo::Default,
        VariableSetKind::VarSetCurrent => PgSetTo::Current,
        _ => return None,
    };

    Some(PgSetStmt {
        name: set_stmt.name().unwrap_or_default().to_string(),
        to,
        is_local: set_stmt.is_local(),
    })
}

/// Returns true if the parse result is a RESET ALL statement.
fn is_reset_all(parse_result: &ParseResult) -> bool {
    use pg_ast::VariableSetKind;

    matches!(
        crate::first_statement(parse_result),
        Some(NodeRef::VariableSetStmt(stmt)) if stmt.kind() == VariableSetKind::VarResetAll
    )
}

/// The table names of a LOCK statement, each split into parts. None for other statements.
pub fn lock_table_names(parse_result: &ParseResult) -> Option<Vec<Vec<String>>> {
    let Some(NodeRef::LockStmt(lock)) = crate::first_statement(parse_result) else {
        return None;
    };
    Some(
        lock.relations()
            .iter()
            .filter_map(|node| match node {
                Some(NodeRef::RangeVar(rv)) if rv.catalogname().unwrap_or_default().is_empty() => {
                    Some(
                        [rv.schemaname(), rv.relname()]
                            .into_iter()
                            .flatten()
                            .filter(|part| !part.is_empty())
                            .map(str::to_string)
                            .collect(),
                    )
                }
                _ => None,
            })
            .collect(),
    )
}

/// Returns true if the parse result is a DISCARD ALL statement.
fn is_discard_all(parse_result: &ParseResult) -> bool {
    use pg_ast::DiscardMode;

    matches!(
        crate::first_statement(parse_result),
        Some(NodeRef::DiscardStmt(stmt)) if stmt.target() == DiscardMode::DiscardAll
    )
}

fn check_transaction_options(
    options: ListRef<'_>,
    read_only_allowed: bool,
) -> Result<(), ParseError> {
    for opt in options {
        let Some(NodeRef::DefElem(def)) = opt else {
            return Err(ParseError::not_supported("transaction option"));
        };
        let arg_is_zero = matches!(constant(def.arg()), Some(Val::Ival(0)));
        match def.defname().unwrap_or_default() {
            "transaction_isolation" => {
                let level = match constant(def.arg()) {
                    Some(Val::Sval(s)) => s.to_lowercase(),
                    _ => {
                        return Err(ParseError::not_supported(
                            "this transaction isolation level",
                        ))
                    }
                };
                if level != "repeatable read" {
                    return Err(ParseError::not_supported(format!(
                        "ISOLATION LEVEL {} (Turso transactions are snapshot isolation, \
                         i.e. REPEATABLE READ)",
                        level.to_uppercase()
                    )));
                }
            }
            "transaction_deferrable" if !arg_is_zero => {
                return Err(ParseError::not_supported("a DEFERRABLE transaction"));
            }
            "transaction_read_only" if !arg_is_zero && !read_only_allowed => {
                return Err(ParseError::not_supported("a READ ONLY transaction"));
            }
            "transaction_deferrable" | "transaction_read_only" => {}
            other => {
                return Err(ParseError::not_supported(format!(
                    "transaction option {other}"
                )))
            }
        }
    }
    Ok(())
}

fn check_set_transaction(parse_result: &ParseResult) -> Result<bool, ParseError> {
    use pg_ast::VariableSetKind;

    match crate::first_statement(parse_result) {
        Some(NodeRef::VariableSetStmt(stmt))
            if stmt.kind() == VariableSetKind::VarSetMulti
                && stmt
                    .name()
                    .unwrap_or_default()
                    .eq_ignore_ascii_case("transaction") =>
        {
            check_transaction_options(stmt.args(), true)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Whether PostgreSQL takes a snapshot to run the statement, which is what
/// counts as a transaction's first query and blocks a later switch to READ
/// WRITE. Transaction control, LOCK, SET, and SHOW run without one;
/// everything else gets a snapshot when it executes, including utility
/// statements like COMMENT ON.
pub fn execution_takes_snapshot(parse_result: &ParseResult) -> bool {
    !matches!(
        crate::first_statement(parse_result),
        Some(
            NodeRef::TransactionStmt(_)
                | NodeRef::LockStmt(_)
                | NodeRef::VariableSetStmt(_)
                | NodeRef::VariableShowStmt(_)
        )
    )
}

/// The access mode a SET TRANSACTION statement names: Some(true) for READ
/// ONLY, Some(false) for READ WRITE, None when the statement is not SET
/// TRANSACTION or names no access mode.
pub fn set_transaction_access_mode(parse_result: &ParseResult) -> Option<bool> {
    use pg_ast::VariableSetKind;

    let Some(NodeRef::VariableSetStmt(stmt)) = crate::first_statement(parse_result) else {
        return None;
    };
    if stmt.kind() != VariableSetKind::VarSetMulti
        || !stmt
            .name()
            .unwrap_or_default()
            .eq_ignore_ascii_case("transaction")
    {
        return None;
    }
    last_access_mode_option(stmt.args())
}

/// The access mode set by a list of transaction options: Some(true) for READ
/// ONLY, Some(false) for READ WRITE, None when no access-mode option appears.
/// PostgreSQL applies the LAST access-mode option when multiple are given,
/// e.g. BEGIN READ ONLY, READ WRITE is READ WRITE.
fn last_access_mode_option(options: ListRef<'_>) -> Option<bool> {
    options
        .iter()
        .filter_map(|opt| {
            let NodeRef::DefElem(def) = opt? else {
                return None;
            };
            if def.defname() != Some("transaction_read_only") {
                return None;
            }
            Some(!matches!(constant(def.arg()), Some(Val::Ival(0))))
        })
        .next_back()
}

/// The byte offset of the table name in a CREATE TABLE statement that names
/// its table without a schema. None for temporary tables and for other
/// statements.
pub fn unqualified_create_table_name_location(parse_result: &ParseResult) -> Option<usize> {
    let Some(NodeRef::CreateStmt(create)) = crate::first_statement(parse_result) else {
        return None;
    };
    let relation = create.relation()?;
    if !relation.schemaname().unwrap_or_default().is_empty() || relation.relpersistence() == b't' {
        return None;
    }
    Some(relation.location() as usize)
}

/// The name that the translation gives the table of a CREATE TABLE IF NOT
/// EXISTS statement, for core to say whether the statement does nothing.
/// None for other statements, for CREATE TEMPORARY TABLE, which the
/// translation refuses, and for a name that the translation refuses.
pub fn create_table_if_not_exists_name(parse_result: &ParseResult) -> Option<ast::QualifiedName> {
    let Some(NodeRef::CreateStmt(create)) = crate::first_statement(parse_result) else {
        return None;
    };
    let relation = create.relation()?;
    if !create.if_not_exists() || relation.relpersistence() == b't' {
        return None;
    }
    PostgreSQLTranslator::new()
        .qualified_name_from_range_var(relation)
        .ok()
}

/// For a CREATE INDEX statement without an index name, the name PostgreSQL
/// chooses and the byte offset of the `ON` keyword, where the name goes in
/// the statement text. The name is `<table>_<columns>_idx`, with a number
/// after `idx` while `name_is_taken(schema, table, name)` says some relation already
/// has the name. The columns have the names of [index_column_names]. None
/// for other statements.
pub fn unnamed_index_name<E>(
    sql: &str,
    parse_result: &ParseResult,
    mut name_is_taken: impl FnMut(Option<&str>, &str, &str) -> Result<bool, E>,
) -> Result<Option<(usize, String)>, E> {
    let Some(NodeRef::IndexStmt(index)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    if !index.idxname().unwrap_or_default().is_empty() {
        return Ok(None);
    }
    let Some(relation) = index.relation() else {
        return Ok(None);
    };
    let table = relation.relname().unwrap_or_default().to_string();
    let schema = (!relation.schemaname().unwrap_or_default().is_empty())
        .then_some(relation.schemaname().unwrap_or_default());

    let columns = index_column_names(index).join("_");
    let name = available_object_name(&table, Some(&columns), "idx", |name| {
        name_is_taken(schema, &table, name)
    })?;
    let scan = crate::scan(sql).expect("a statement that parses also scans");
    let tokens = scan.tokens();
    let relation =
        usize::try_from(relation.location()).expect("a table of a statement has a place");
    let on_location = tokens[on_keyword_of_create_index(tokens, relation)].start;
    Ok(Some((on_location as usize, name)))
}

/// The index in `tokens` of the `ON` before the table. `relation` is the table's byte offset.
pub(crate) fn on_keyword_of_create_index(tokens: &[pg_lexer::Token], relation: usize) -> usize {
    tokens
        .iter()
        .rposition(|token| {
            token.code == pg_grammar_tables::active::tok::ON && (token.start as usize) < relation
        })
        .expect("CREATE INDEX has ON before its table")
}

/// Port of `ChooseIndexColumnNames` (indexcmds.c).
pub(crate) fn index_column_names(index: View<'_, IndexStmt>) -> Vec<String> {
    let mut column_names: Vec<String> = Vec::new();
    for param in index
        .index_params()
        .iter()
        .chain(index.index_including_params())
    {
        let Some(NodeRef::IndexElem(elem)) = param else {
            continue;
        };
        let name = if elem.name().unwrap_or_default().is_empty() {
            match derived_column_name(elem.expr()) {
                Some(ColumnName::Known(name)) => name,
                // PostgreSQL refuses a subquery in an index expression.
                Some(ColumnName::OfStarSubquery) | None => "expr".to_string(),
            }
        } else {
            elem.name().unwrap_or_default().to_string()
        };
        let mut unique_name = name.clone();
        let mut number = 0;
        while column_names.contains(&unique_name) {
            number += 1;
            let suffix = number.to_string();
            let prefix = char_boundary_prefix(&name, MAX_IDENTIFIER_BYTES - suffix.len());
            unique_name = format!("{prefix}{suffix}");
        }
        column_names.push(unique_name);
    }
    column_names
}

/// PostgreSQL keeps only the first 63 bytes (NAMEDATALEN - 1) of an
/// identifier, and refuses an enum label longer than that.
const MAX_IDENTIFIER_BYTES: usize = 63;

/// `s` cut to the longest identifier, at the end of a character.
pub fn clip_to_identifier_length(s: &str) -> &str {
    char_boundary_prefix(s, MAX_IDENTIFIER_BYTES)
}

/// Chooses a generated relation name, adding a suffix until the namespace
/// accepts it. Rebuild each candidate so the suffix fits in the identifier limit.
pub fn available_object_name<E>(
    table: &str,
    columns: Option<&str>,
    label: &str,
    mut is_taken: impl FnMut(&str) -> Result<bool, E>,
) -> Result<String, E> {
    let mut name = make_object_name(table, columns, label);
    let mut number = 0;
    while is_taken(&name)? {
        number += 1;
        name = make_object_name(table, columns, &format!("{label}{number}"));
    }
    Ok(name)
}

/// PostgreSQL's makeObjectName: `<table>_<columns>_<label>`, omitting the
/// column part for primary keys. Shorten the longer part first, preserving
/// the label and UTF-8 boundaries, so the name can be referred to again.
pub fn make_object_name(table: &str, columns: Option<&str>, label: &str) -> String {
    let available = MAX_IDENTIFIER_BYTES - label.len() - 1 - usize::from(columns.is_some());
    let (mut table_len, mut columns_len) = (table.len(), columns.map_or(0, str::len));
    while table_len + columns_len > available {
        if table_len > columns_len {
            table_len -= 1;
        } else {
            columns_len -= 1;
        }
    }
    let table = char_boundary_prefix(table, table_len);
    match columns {
        Some(columns) => format!(
            "{table}_{}_{label}",
            char_boundary_prefix(columns, columns_len)
        ),
        None => format!("{table}_{label}"),
    }
}

/// The longest prefix of `s` that has at most `max_len` bytes and does not
/// split a character.
fn char_boundary_prefix(s: &str, max_len: usize) -> &str {
    let mut len = max_len.min(s.len());
    while !s.is_char_boundary(len) {
        len -= 1;
    }
    &s[..len]
}

/// Try to extract a SHOW statement from a PG parse result.
/// Returns None if the statement is not a SHOW.
fn try_extract_show(parse_result: &ParseResult) -> Option<PgShowStmt> {
    let Some(NodeRef::VariableShowStmt(show_stmt)) = crate::first_statement(parse_result) else {
        return None;
    };

    Some(PgShowStmt {
        name: show_stmt.name().unwrap_or_default().to_string(),
    })
}

#[derive(Debug, Clone)]
pub struct PgCreateSchemaStmt {
    pub name: String,
    pub if_not_exists: bool,
    /// The statements written after the schema name, with their objects
    /// placed in the new schema, in the order PostgreSQL runs them.
    pub elements: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PgDropSchemaStmt {
    pub name: String,
    pub if_exists: bool,
    pub cascade: bool,
}

/// Try to extract a CREATE SCHEMA statement from the parse output.
fn try_extract_create_schema(
    parse_result: &ParseResult,
) -> Result<Option<PgCreateSchemaStmt>, ParseError> {
    let Some(NodeRef::CreateSchemaStmt(cs)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    if cs.authrole().is_some() {
        return Err(ParseError::not_supported("CREATE SCHEMA ... AUTHORIZATION"));
    }
    Ok(Some(PgCreateSchemaStmt {
        if_not_exists: cs.if_not_exists(),
        name: cs.schemaname().unwrap_or_default().to_string(),
        elements: create_schema_elements(cs.schema_elts(), cs.schemaname().unwrap_or_default())?,
    }))
}

/// The SQL of each statement embedded in CREATE SCHEMA, like PostgreSQL's
/// transformCreateSchemaStmtElements(): an object named without a schema
/// goes to the new schema, an object named with another schema is an error,
/// and the statements run grouped by kind, so that a view can come before
/// the table it reads.
fn create_schema_elements(elements: ListRef<'_>, schema: &str) -> Result<Vec<String>, ParseError> {
    // The schemas are set in a copy of the arena, made once for all elements: the parse
    // may only be read.
    let mut tree: Option<pg_ast::Ast> = None;
    let mut elements = elements
        .iter()
        .map(|element| {
            let element = element.expect("CREATE SCHEMA elements are statements");
            let tree = tree.get_or_insert_with(|| element.ast().clone());
            let (order, relation) = match element {
                NodeRef::CreateSeqStmt(stmt) => (0, stmt.sequence()),
                NodeRef::CreateStmt(stmt) => (1, stmt.relation()),
                NodeRef::ViewStmt(stmt) => (2, stmt.view()),
                NodeRef::IndexStmt(stmt) => (3, stmt.relation()),
                NodeRef::CreateTrigStmt(stmt) => (4, stmt.relation()),
                NodeRef::GrantStmt(_) => (5, None),
                other => unreachable!("CREATE SCHEMA cannot contain {other:?}"),
            };
            if let Some(relation) = relation {
                let relation_schema = relation.schemaname().unwrap_or_default();
                if relation_schema.is_empty() {
                    let schemaname = tree
                        .strs_mut()
                        .push(schema)
                        .map_err(|_| ParseError::internal_error("no room for a string in the tree"))?;
                    tree.get_mut(relation.id()).schemaname = Some(schemaname);
                } else if relation_schema != schema {
                    return Err(ParseError::sqlstate(ERRCODE_INVALID_SCHEMA_DEFINITION, format!(
                            "CREATE specifies a schema ({relation_schema}) different from the one being created ({schema})"
                        )));
                }
            }
            let sql = pg_deparse::deparse_stmt(tree, element.id())
                .map_err(|e| ParseError::sqlstate(ERRCODE_FEATURE_NOT_SUPPORTED, e.to_string()))?;
            Ok((order, sql))
        })
        .collect::<Result<Vec<_>, ParseError>>()?;
    elements.sort_by_key(|(order, _)| *order);
    Ok(elements.into_iter().map(|(_, sql)| sql).collect())
}

/// Try to extract a DROP SCHEMA statement from pg_query parse output.
fn try_extract_drop_schema(parse_result: &ParseResult) -> Option<PgDropSchemaStmt> {
    use pg_ast::{DropBehavior, ObjectType};

    let Some(NodeRef::DropStmt(drop)) = crate::first_statement(parse_result) else {
        return None;
    };
    let remove_type = drop.remove_type();
    if remove_type != ObjectType::ObjectSchema {
        return None;
    }

    if drop.objects().len() != 1 {
        return None;
    }
    // Extract schema name from first object (String node)
    let obj = drop.objects().first()?;
    let obj_node = obj?;
    let name = match obj_node {
        NodeRef::String(s) => s.sval().to_string(),
        _ => return None,
    };

    let cascade = drop.behavior() == DropBehavior::DropCascade;

    Some(PgDropSchemaStmt {
        name,
        if_exists: drop.missing_ok(),
        cascade,
    })
}

/// DROP TABLE, DROP VIEW or DROP MATERIALIZED VIEW that names several
/// relations or has CASCADE. The frontend runs it as one DROP statement for
/// each relation it drops.
#[derive(Debug, Clone)]
pub struct PgDropRelationsStmt {
    /// `TABLE`, `VIEW` or `MATERIALIZED VIEW`.
    pub kind: &'static str,
    /// The parts of each name: the relation, or its schema and the relation.
    pub names: Vec<Vec<String>>,
    pub if_exists: bool,
    pub cascade: bool,
}

/// The DROP statement of `parse_result` when the frontend runs it as several
/// statements: a DROP of tables or views with CASCADE or with several names.
fn try_extract_drop_relations(parse_result: &ParseResult) -> Option<PgDropRelationsStmt> {
    use pg_ast::{DropBehavior, ObjectType};

    let Some(NodeRef::DropStmt(drop)) = crate::first_statement(parse_result) else {
        return None;
    };
    let kind = match drop.remove_type() {
        ObjectType::ObjectTable => "TABLE",
        ObjectType::ObjectView => "VIEW",
        ObjectType::ObjectMatview => "MATERIALIZED VIEW",
        _ => return None,
    };
    let cascade = drop.behavior() == DropBehavior::DropCascade;
    if !cascade && drop.objects().len() < 2 {
        return None;
    }
    let names = drop
        .objects()
        .iter()
        .map(|object| match object? {
            NodeRef::List(list) => list
                .items()
                .iter()
                .map(|part| match part? {
                    NodeRef::String(part) => Some(part.sval().to_string()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some(PgDropRelationsStmt {
        kind,
        names,
        if_exists: drop.missing_ok(),
        cascade,
    })
}

/// TRUNCATE that names several tables. The frontend runs one TRUNCATE per
/// table, in the order written.
#[derive(Debug, Clone)]
pub struct PgTruncateStmt {
    /// The parts of each name: the table, or its schema and the table.
    pub names: Vec<Vec<String>>,
}

/// Extracts a TRUNCATE of several tables for the frontend to run.
fn try_extract_truncate(parse_result: &ParseResult) -> Result<Option<PgTruncateStmt>, ParseError> {
    let Some(NodeRef::TruncateStmt(truncate)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    if truncate.relations().len() < 2 {
        return Ok(None);
    }
    check_truncate_options(truncate)?;
    let mut names = Vec::with_capacity(truncate.relations().len());
    for node in truncate.relations() {
        let Some(NodeRef::RangeVar(rv)) = node else {
            return Err(ParseError::internal_error("TRUNCATE: missing table name"));
        };
        if !rv.catalogname().unwrap_or_default().is_empty() {
            return Err(ParseError::not_supported("a cross-database reference"));
        }
        let mut parts = Vec::with_capacity(2);
        if !rv.schemaname().unwrap_or_default().is_empty() {
            parts.push(rv.schemaname().unwrap_or_default().to_string());
        }
        parts.push(rv.relname().unwrap_or_default().to_string());
        names.push(parts);
    }
    Ok(Some(PgTruncateStmt { names }))
}

fn check_truncate_options(truncate: View<'_, TruncateStmt>) -> Result<(), ParseError> {
    if truncate.restart_seqs() {
        return Err(
            ParseError::not_supported("TRUNCATE ... RESTART IDENTITY").with_hint(
                "Run TRUNCATE, then run SELECT setval('seq', 1, false) for each sequence the table's columns own (use its start value if that is not 1).",
            ),
        );
    }
    if truncate.behavior() == pg_ast::DropBehavior::DropCascade {
        return Err(ParseError::not_supported("TRUNCATE ... CASCADE").with_hint(
            "Remove CASCADE, and list the referencing tables in the same TRUNCATE statement.",
        ));
    }
    Ok(())
}

/// A REFRESH MATERIALIZED VIEW statement. Turso materialized views are live
/// (auto-updating), so REFRESH does nothing.
#[derive(Debug, Clone)]
pub struct PgRefreshMatviewStmt {
    /// The name of the materialized view, as written.
    pub name: String,
}

/// Extracts a REFRESH MATERIALIZED VIEW statement.
fn try_extract_refresh_matview(
    parse_result: &ParseResult,
) -> Result<Option<PgRefreshMatviewStmt>, ParseError> {
    let Some(NodeRef::RefreshMatViewStmt(refresh)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    if refresh.skip_data() {
        return Err(ParseError::not_supported(
            "REFRESH MATERIALIZED VIEW ... WITH NO DATA",
        ));
    }
    let name = refresh
        .relation()
        .map(|relation| relation.relname().unwrap_or_default().to_string())
        .unwrap_or_default();
    Ok(Some(PgRefreshMatviewStmt { name }))
}

/// Returns true if the parse result is a DROP MATERIALIZED VIEW statement.
/// It translates to the same DROP VIEW as DROP VIEW does.
pub fn is_drop_matview(parse_result: &ParseResult) -> bool {
    use pg_ast::ObjectType;

    matches!(
        crate::first_statement(parse_result),
        Some(NodeRef::DropStmt(drop)) if drop.remove_type() == ObjectType::ObjectMatview
    )
}

/// A GRANT or REVOKE statement on tables, sequences or schemas. The
/// frontend checks that its objects and roles exist, expands `ALL TABLES IN
/// SCHEMA` and `ALL SEQUENCES IN SCHEMA`, and hands the engine a statement
/// that changes the privileges stored with each relation or schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgGrantStmt {
    /// `REVOKE ... FROM roles` rather than `GRANT ... TO roles`.
    pub revoke: bool,
    /// The privileges, each with the columns that it is on, such as
    /// `SELECT (a, b)`. Only a privilege on tables can have columns.
    pub privileges: Vec<ast::AccessPrivilege>,
    /// `ON SEQUENCE` or `ON ALL SEQUENCES IN SCHEMA` rather than tables.
    pub on_sequences: bool,
    pub tables: PgGrantTables,
    pub roles: Vec<PgGrantee>,
}

/// The relations of a GRANT or REVOKE statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgGrantTables {
    /// `ON [TABLE] t, s.u`: the names the tables have in the engine, as for
    /// any other statement, so that `pg_catalog.pg_class` names the catalog
    /// table.
    Named(Vec<ast::QualifiedName>),
    /// `ON ALL TABLES IN SCHEMA s, ...`: the schemas.
    AllInSchemas(Vec<String>),
    /// `ON SCHEMA s, ...`: the schemas themselves.
    Schemas(Vec<String>),
}

/// A role that a GRANT gives privileges to or a REVOKE takes them from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgGrantee {
    /// `PUBLIC`, every role.
    Public,
    /// `CURRENT_ROLE` or `CURRENT_USER`: the role the session runs as now.
    CurrentRole,
    /// `SESSION_USER`: the role the session logged in as.
    SessionUser,
    /// A role by name.
    Role(String),
}

impl PgGrantee {
    /// The grantee as the engine's GRANT names it.
    pub fn to_ast(&self) -> ast::Grantee {
        match self {
            PgGrantee::Public => ast::Grantee::Public,
            PgGrantee::CurrentRole => ast::Grantee::Role(ast::RoleSpec::CurrentRole),
            PgGrantee::SessionUser => ast::Grantee::Role(ast::RoleSpec::SessionUser),
            PgGrantee::Role(name) => ast::Grantee::Role(ast::RoleSpec::Name(name.clone())),
        }
    }
}

/// Extracts a GRANT or REVOKE statement on tables, sequences or schemas.
/// Only privileges on relations, on their columns and on schemas are stored,
/// so other objects, grant options and `GRANTED BY` are rejected rather than
/// reported as done. `RESTRICT` and `CASCADE` are accepted: without grant options no
/// privilege depends on another, so both revoke the same.
fn try_extract_grant(parse_result: &ParseResult) -> Result<Option<PgGrantStmt>, ParseError> {
    use pg_ast::{GrantTargetType, ObjectType, RoleSpecType};

    let Some(NodeRef::GrantStmt(grant)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    let statement = if grant.is_grant() { "GRANT" } else { "REVOKE" };
    let on_schemas = grant.objtype() == ObjectType::ObjectSchema;
    let on_sequences = if grant.objtype() == ObjectType::ObjectSequence {
        true
    } else if grant.objtype() == ObjectType::ObjectTable || on_schemas {
        false
    } else {
        return Err(ParseError::not_supported(format!(
            "{statement} on objects other than tables, sequences and schemas"
        )));
    };
    // As in PostgreSQL, only a statement on tables can have privileges on
    // columns.
    let columns_allowed = !on_schemas && !on_sequences;
    let mut privileges: Vec<ast::AccessPrivilege> = Vec::new();
    // pg_query gives `ALL [PRIVILEGES]` as no privileges.
    if grant.privileges().is_empty() {
        privileges.push(ast::Privilege::All.into());
    }
    for privilege in grant.privileges() {
        let Some(NodeRef::AccessPriv(privilege)) = privilege else {
            return Err(ParseError::internal_error(format!(
                "{statement}: unexpected privilege node"
            )));
        };
        if privilege.cols().is_empty() {
            let privilege = if on_schemas {
                schema_privilege(privilege.priv_name().unwrap_or_default())?
            } else {
                relation_privilege(privilege.priv_name().unwrap_or_default(), on_sequences)?
            };
            privileges.push(privilege.into());
            continue;
        }
        if !columns_allowed {
            return Err(ParseError::sqlstate(
                ERRCODE_INVALID_GRANT_OPERATION,
                "column privileges are only valid for relations",
            ));
        }
        let columns = privilege
            .cols()
            .iter()
            .map(|column| match column {
                Some(NodeRef::String(column)) => Ok(ast::Name::exact(column.sval().to_string())),
                _ => Err(ParseError::internal_error(format!(
                    "{statement}: unexpected column node"
                ))),
            })
            .collect::<Result<_, _>>()?;
        privileges.push(ast::AccessPrivilege {
            // pg_query gives `ALL [PRIVILEGES] (columns)` as no name.
            privilege: if privilege.priv_name().unwrap_or_default().is_empty() {
                ast::Privilege::All
            } else {
                relation_privilege(privilege.priv_name().unwrap_or_default(), false)?
            },
            columns,
        });
    }
    if grant.grant_option() {
        return Err(ParseError::not_supported(if grant.is_grant() {
            "GRANT ... WITH GRANT OPTION"
        } else {
            "REVOKE GRANT OPTION FOR"
        }));
    }
    if grant.grantor().is_some() {
        return Err(ParseError::not_supported(format!(
            "{statement} ... GRANTED BY"
        )));
    }
    let tables = match grant.targtype() {
        GrantTargetType::AclTargetObject if on_schemas => PgGrantTables::Schemas(
            grant
                .objects()
                .iter()
                .map(|object| match object {
                    Some(NodeRef::String(schema)) => Ok(schema.sval().to_string()),
                    _ => Err(ParseError::internal_error(format!(
                        "{statement}: unexpected schema node"
                    ))),
                })
                .collect::<Result<_, _>>()?,
        ),
        GrantTargetType::AclTargetObject => PgGrantTables::Named(
            grant
                .objects()
                .iter()
                .map(|object| match object {
                    Some(NodeRef::RangeVar(table)) => {
                        PostgreSQLTranslator::new().qualified_name_from_range_var(table)
                    }
                    _ => Err(ParseError::internal_error(format!(
                        "{statement}: unexpected table node"
                    ))),
                })
                .collect::<Result<_, _>>()?,
        ),
        GrantTargetType::AclTargetAllInSchema => PgGrantTables::AllInSchemas(
            grant
                .objects()
                .iter()
                .map(|object| match object {
                    Some(NodeRef::String(schema)) => Ok(schema.sval().to_string()),
                    _ => Err(ParseError::internal_error(format!(
                        "{statement}: unexpected schema node"
                    ))),
                })
                .collect::<Result<_, _>>()?,
        ),
        _ => {
            return Err(ParseError::not_supported(format!(
                "{statement} on objects other than tables, sequences and schemas"
            )))
        }
    };
    let roles = grant
        .grantees()
        .iter()
        .map(|grantee| {
            let Some(NodeRef::RoleSpec(role)) = grantee else {
                return Err(ParseError::internal_error(format!(
                    "{statement}: unexpected role node"
                )));
            };
            match role.roletype() {
                RoleSpecType::RolespecPublic => Ok(PgGrantee::Public),
                RoleSpecType::RolespecCurrentRole | RoleSpecType::RolespecCurrentUser => {
                    Ok(PgGrantee::CurrentRole)
                }
                RoleSpecType::RolespecSessionUser => Ok(PgGrantee::SessionUser),
                RoleSpecType::RolespecCstring => Ok(PgGrantee::Role(
                    role.rolename().unwrap_or_default().to_string(),
                )),
            }
        })
        .collect::<Result<_, _>>()?;
    Ok(Some(PgGrantStmt {
        revoke: !grant.is_grant(),
        privileges,
        on_sequences,
        tables,
        roles,
    }))
}

/// The privilege on tables, or on sequences when `on_sequences` is set, that
/// `name` names, which pg_query gives in lower case. USAGE is accepted on
/// tables too, since `ON TABLE` can name a sequence; the frontend refuses it
/// for each relation that is not one.
fn relation_privilege(name: &str, on_sequences: bool) -> Result<ast::Privilege, ParseError> {
    let privilege = match (name, on_sequences) {
        ("select", _) => Some(ast::Privilege::Select),
        ("update", _) => Some(ast::Privilege::Update),
        ("usage", _) => Some(ast::Privilege::Usage),
        ("insert", false) => Some(ast::Privilege::Insert),
        ("delete", false) => Some(ast::Privilege::Delete),
        ("truncate", false) => Some(ast::Privilege::Truncate),
        ("references", false) => Some(ast::Privilege::References),
        ("trigger", false) => Some(ast::Privilege::Trigger),
        ("maintain", false) => Some(ast::Privilege::Maintain),
        _ => None,
    };
    privilege.ok_or_else(|| {
        ParseError::sqlstate(
            ERRCODE_INVALID_GRANT_OPERATION,
            format!(
                "invalid privilege type {} for {}",
                name.to_uppercase(),
                if on_sequences { "sequence" } else { "table" }
            ),
        )
    })
}

/// The privilege on schemas that `name` names, which pg_query gives in
/// lower case. A schema has USAGE and CREATE only, and PostgreSQL names
/// TEMPORARY `TEMP` in the error.
fn schema_privilege(name: &str) -> Result<ast::Privilege, ParseError> {
    match name {
        "usage" => Ok(ast::Privilege::Usage),
        "create" => Ok(ast::Privilege::Create),
        _ => Err(ParseError::sqlstate(
            ERRCODE_INVALID_GRANT_OPERATION,
            format!(
                "invalid privilege type {} for schema",
                match name {
                    "temporary" | "temp" => "TEMP".to_string(),
                    other => other.to_uppercase(),
                }
            ),
        )),
    }
}

/// A COMMENT ON statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgCommentOnStmt {
    pub object: PgCommentObject,
    /// The comment, or None when the statement removes it: `IS NULL` and
    /// `IS ''` both do.
    pub comment: Option<String>,
}

/// What a COMMENT ON statement comments on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgCommentObject {
    /// A relation, of the kind the statement says it is.
    Relation {
        kind: ast::RelationKind,
        schema: Option<String>,
        name: String,
    },
    Column {
        schema: Option<String>,
        table: String,
        column: String,
    },
    Schema(String),
    Function(PgFunctionTarget),
    /// A kind of object whose comments are not stored, named as the
    /// statement names it, such as `TYPE`.
    Unsupported(&'static str),
}

/// Extracts a COMMENT ON statement.
fn try_extract_comment_on(parse_result: &ParseResult) -> Option<PgCommentOnStmt> {
    use pg_ast::ObjectType;

    let Some(NodeRef::CommentStmt(comment)) = crate::first_statement(parse_result) else {
        return None;
    };
    let names = comment
        .object()
        .map(comment_object_names)
        .unwrap_or_default();
    let object_type = Some(comment.objtype());
    let relation_kind = match object_type {
        Some(ObjectType::ObjectTable) => Some(ast::RelationKind::Table),
        Some(ObjectType::ObjectView) => Some(ast::RelationKind::View),
        Some(ObjectType::ObjectMatview) => Some(ast::RelationKind::MaterializedView),
        Some(ObjectType::ObjectIndex) => Some(ast::RelationKind::Index),
        Some(ObjectType::ObjectSequence) => Some(ast::RelationKind::Sequence),
        _ => None,
    };
    let object = match (relation_kind, object_type, names.as_slice()) {
        (Some(kind), _, [name]) => PgCommentObject::Relation {
            kind,
            schema: None,
            name: name.clone(),
        },
        (Some(kind), _, [schema, name]) => PgCommentObject::Relation {
            kind,
            schema: Some(schema.clone()),
            name: name.clone(),
        },
        (None, Some(ObjectType::ObjectColumn), [table, column]) => PgCommentObject::Column {
            schema: None,
            table: table.clone(),
            column: column.clone(),
        },
        (None, Some(ObjectType::ObjectColumn), [schema, table, column]) => {
            PgCommentObject::Column {
                schema: Some(schema.clone()),
                table: table.clone(),
                column: column.clone(),
            }
        }
        (None, Some(ObjectType::ObjectSchema), [schema]) => PgCommentObject::Schema(schema.clone()),
        (None, Some(ObjectType::ObjectFunction), [_] | [_, _]) => {
            let Some(NodeRef::ObjectWithArgs(function)) = comment.object() else {
                return None;
            };
            match function_target(function) {
                Ok(target) => PgCommentObject::Function(target),
                Err(_) => PgCommentObject::Unsupported("FUNCTION"),
            }
        }
        _ => PgCommentObject::Unsupported(match object_type {
            Some(ObjectType::ObjectType) => "TYPE",
            Some(ObjectType::ObjectDomain) => "DOMAIN",
            Some(ObjectType::ObjectFunction) => "FUNCTION",
            Some(ObjectType::ObjectTabconstraint | ObjectType::ObjectDomconstraint) => "CONSTRAINT",
            Some(ObjectType::ObjectDatabase) => "DATABASE",
            Some(ObjectType::ObjectExtension) => "EXTENSION",
            Some(ObjectType::ObjectRole) => "ROLE",
            Some(ObjectType::ObjectTrigger) => "TRIGGER",
            Some(ObjectType::ObjectPolicy) => "POLICY",
            Some(ObjectType::ObjectColumn) => "COLUMN with a database name",
            Some(
                ObjectType::ObjectTable
                | ObjectType::ObjectView
                | ObjectType::ObjectMatview
                | ObjectType::ObjectIndex
                | ObjectType::ObjectSequence,
            ) => "a relation with a database name",
            _ => "this kind of object",
        }),
    };
    Some(PgCommentOnStmt {
        object,
        comment: (!comment.comment().unwrap_or_default().is_empty())
            .then(|| comment.comment().unwrap_or_default().to_string()),
    })
}

/// The names in the object of a COMMENT ON statement, such as
/// `["s", "t", "a"]` for `COMMENT ON COLUMN s.t.a`.
fn comment_object_names(node: NodeRef<'_>) -> Vec<String> {
    let strings = |items: ListRef<'_>| {
        items
            .iter()
            .filter_map(|item| match item {
                Some(NodeRef::String(s)) => Some(s.sval().to_string()),
                _ => None,
            })
            .collect()
    };
    match node {
        NodeRef::String(s) => vec![s.sval().to_string()],
        NodeRef::List(list) => strings(list.items()),
        NodeRef::TypeName(type_name) => strings(type_name.names()),
        NodeRef::ObjectWithArgs(function) => strings(function.objname()),
        _ => Vec::new(),
    }
}

/// Extracted COPY FROM statement info for use by the connection layer.
#[derive(Debug, Clone)]
pub struct PgCopyFromStmt {
    pub table_name: String,
    pub schema_name: Option<String>,
    pub columns: Option<Vec<String>>,
    pub filename: String,
    pub delimiter: Option<String>,
    pub header: bool,
    pub null_string: Option<String>,
}

/// Try to extract a COPY FROM file statement from pg_query parse output.
/// Returns None if the statement is not a COPY FROM with a filename.
fn try_extract_copy_from(parse_result: &ParseResult) -> Result<Option<PgCopyFromStmt>, ParseError> {
    let Some(NodeRef::CopyStmt(copy)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };

    // Only handle COPY FROM with a file path (not STDIN, not COPY TO)
    if !copy.is_from() || copy.filename().unwrap_or_default().is_empty() || copy.is_program() {
        return Ok(None);
    }
    if copy.where_clause().is_some() {
        return Err(ParseError::not_supported("COPY FROM ... WHERE")
            .with_hint("COPY into a staging table, then INSERT INTO ... SELECT ... WHERE."));
    }

    let Some(relation) = copy.relation() else {
        return Ok(None);
    };
    let table_name = relation.relname().unwrap_or_default().to_string();
    let schema_name = (!relation.schemaname().unwrap_or_default().is_empty())
        .then(|| relation.schemaname().unwrap_or_default().to_string());

    let columns = if copy.attlist().is_empty() {
        None
    } else {
        Some(extract_key_columns(copy.attlist())?)
    };

    let mut delimiter = None;
    let mut header = false;
    let mut null_string = None;

    for opt in copy.options() {
        let Some(NodeRef::DefElem(def)) = opt else {
            return Err(ParseError::internal_error("COPY: unexpected option node"));
        };
        match def.defname().unwrap_or_default() {
            "format" => {
                // Only support text format for now
                let val = copy_string_option(def)?;
                if val.to_lowercase() != "text" {
                    return Err(ParseError::not_supported(format!("COPY FORMAT {val}"))
                        .with_hint("Use FORMAT text."));
                }
            }
            "delimiter" => {
                let val = copy_string_option(def)?;
                if val.len() != 1 {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        "COPY delimiter must be a single one-byte character",
                    ));
                }
                delimiter = Some(val);
            }
            "header" => {
                let unsupported = || {
                    ParseError::not_supported("this COPY HEADER value")
                        .with_hint("Use HEADER true; the header line is skipped but not checked.")
                };
                header = match def.arg() {
                    None => true,
                    Some(NodeRef::Boolean(b)) => b.boolval(),
                    Some(NodeRef::Integer(i)) if matches!(i.ival(), 0 | 1) => i.ival() == 1,
                    Some(NodeRef::String(s)) => match s.sval().to_lowercase().as_str() {
                        "true" | "on" | "1" => true,
                        "false" | "off" | "0" => false,
                        _ => return Err(unsupported()),
                    },
                    _ => return Err(unsupported()),
                };
            }
            "null" => null_string = Some(copy_string_option(def)?),
            "encoding" => {
                let val = copy_string_option(def)?;
                if !matches!(val.to_lowercase().as_str(), "utf8" | "utf-8" | "unicode") {
                    return Err(ParseError::not_supported(format!("COPY ENCODING {val}"))
                        .with_hint("Convert the data to UTF8 and leave out ENCODING."));
                }
            }
            "freeze" => {
                let freeze = match def.arg() {
                    None => true,
                    Some(NodeRef::Boolean(b)) => b.boolval(),
                    Some(NodeRef::Integer(i)) if matches!(i.ival(), 0 | 1) => i.ival() == 1,
                    Some(NodeRef::String(s)) => {
                        !matches!(s.sval().to_lowercase().as_str(), "false" | "off" | "0")
                    }
                    _ => true,
                };
                if freeze {
                    return Err(
                        ParseError::not_supported("COPY ... FREEZE").with_hint("Remove FREEZE.")
                    );
                }
            }
            other => {
                return Err(ParseError::not_supported(format!(
                    "COPY option {}",
                    other.to_uppercase()
                )))
            }
        }
    }

    Ok(Some(PgCopyFromStmt {
        table_name,
        schema_name,
        columns,
        filename: copy.filename().unwrap_or_default().to_string(),
        delimiter,
        header,
        null_string,
    }))
}

/// A statement that the PostgreSQL frontend runs itself instead of
/// translating it: the translator refuses all of these. One variant per kind,
/// so that callers which must decide something for each of them (the
/// frontend runs them, a server classifies them) match it exhaustively and a
/// new kind is a compile error there instead of a statement that falls
/// through.
pub enum FrontendStmt {
    /// SET, SET ... TO DEFAULT, SET ... FROM CURRENT or RESET of one parameter.
    Set(PgSetStmt),
    /// SET TRANSACTION or SET SESSION CHARACTERISTICS AS TRANSACTION.
    SetTransaction,
    Show(PgShowStmt),
    ResetAll,
    DiscardAll,
    CreateSchema(PgCreateSchemaStmt),
    DropSchema(PgDropSchemaStmt),
    DropRelations(PgDropRelationsStmt),
    CreateFunction(Box<PgCreateFunctionStmt>),
    DropFunction(PgDropFunctionStmt),
    Truncate(PgTruncateStmt),
    RefreshMatview(PgRefreshMatviewStmt),
    CommentOn(PgCommentOnStmt),
    Grant(PgGrantStmt),
    CopyFrom(PgCopyFromStmt),
    CopyTo(crate::copy::CopyToStdout),
    Prepare(crate::prepared::PgPrepareStmt),
    Deallocate(crate::prepared::PgDeallocateStmt),
    /// CREATE TYPE AS ENUM, CREATE DOMAIN, ALTER TYPE or DROP TYPE. The frontend writes the
    /// pg_type rows itself.
    TypeCatalog(crate::type_stmt::PgTypeCatalogStmt),
}

/// The statement of `parse_result` if the frontend runs it itself, `None` if
/// it is translated.
pub fn frontend_stmt(
    sql: &str,
    parse_result: &ParseResult,
) -> Result<Option<FrontendStmt>, ParseError> {
    if let Some(stmt) = try_extract_create_function(sql, parse_result)? {
        return Ok(Some(FrontendStmt::CreateFunction(Box::new(stmt))));
    }
    if let Some(stmt) = crate::type_stmt::try_extract_type_statement(sql, parse_result)? {
        return Ok(Some(FrontendStmt::TypeCatalog(stmt)));
    }
    if let Some(stmt) = crate::prepared::try_extract_prepare(parse_result)? {
        return Ok(Some(FrontendStmt::Prepare(stmt)));
    }
    if let Some(stmt) = crate::prepared::try_extract_deallocate(parse_result) {
        return Ok(Some(FrontendStmt::Deallocate(stmt)));
    }
    if let Some(stmt) = try_extract_set(parse_result) {
        return Ok(Some(FrontendStmt::Set(stmt)));
    }
    if check_set_transaction(parse_result)? {
        return Ok(Some(FrontendStmt::SetTransaction));
    }
    if let Some(stmt) = try_extract_show(parse_result) {
        return Ok(Some(FrontendStmt::Show(stmt)));
    }
    if is_reset_all(parse_result) {
        return Ok(Some(FrontendStmt::ResetAll));
    }
    if is_discard_all(parse_result) {
        return Ok(Some(FrontendStmt::DiscardAll));
    }
    if let Some(stmt) = try_extract_create_schema(parse_result)? {
        return Ok(Some(FrontendStmt::CreateSchema(stmt)));
    }
    if let Some(stmt) = try_extract_drop_schema(parse_result) {
        return Ok(Some(FrontendStmt::DropSchema(stmt)));
    }
    if let Some(stmt) = try_extract_drop_function(parse_result)? {
        return Ok(Some(FrontendStmt::DropFunction(stmt)));
    }
    if let Some(stmt) = try_extract_drop_relations(parse_result) {
        return Ok(Some(FrontendStmt::DropRelations(stmt)));
    }
    if let Some(stmt) = try_extract_truncate(parse_result)? {
        return Ok(Some(FrontendStmt::Truncate(stmt)));
    }
    if let Some(stmt) = try_extract_refresh_matview(parse_result)? {
        return Ok(Some(FrontendStmt::RefreshMatview(stmt)));
    }
    if let Some(stmt) = try_extract_comment_on(parse_result) {
        return Ok(Some(FrontendStmt::CommentOn(stmt)));
    }
    if let Some(stmt) = try_extract_grant(parse_result)? {
        return Ok(Some(FrontendStmt::Grant(stmt)));
    }
    if let Some(stmt) = try_extract_copy_from(parse_result)? {
        return Ok(Some(FrontendStmt::CopyFrom(stmt)));
    }
    if let Some(stmt) = crate::copy::try_extract_copy_to_stdout(sql, parse_result)? {
        return Ok(Some(FrontendStmt::CopyTo(stmt)));
    }
    Ok(None)
}

/// A CREATE FUNCTION statement for a function written in SQL.
#[derive(Debug, Clone)]
pub struct PgCreateFunctionStmt {
    /// The schema the statement names, None when it names none.
    pub schema: Option<String>,
    pub name: String,
    pub or_replace: bool,
    pub definition: SqlFunctionDefinition,
    /// The statement's own text, which is what the frontend stores.
    pub sql: String,
}

/// What a `CREATE FUNCTION ... LANGUAGE sql` statement defines, apart from
/// the function's name.
#[derive(Debug, Clone)]
pub struct SqlFunctionDefinition {
    pub parameters: Vec<SqlFunctionParameter>,
    /// The return type as written. PostgreSQL checks its modifiers, then ignores them.
    pub return_type: ast::Type,
    pub volatility: FunctionVolatility,
    /// The body as written, PostgreSQL's `pg_proc.prosrc`.
    pub source: String,
    /// The one expression that the body selects, as written. It has no cast to the return
    /// type: the typer checks it against the return type.
    pub body: ast::Expr,
    pub hints: FunctionPlannerHints,
}

/// What CREATE FUNCTION says about how the planner may treat a function.
/// tursopg inlines the function where it is called, so these only show in
/// `pg_proc`.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionPlannerHints {
    /// STRICT, which tursopg allows only for a function without parameters.
    pub strict: bool,
    pub leakproof: bool,
    /// The letter of `pg_proc.proparallel`: `s`afe, `r`estricted or `u`nsafe.
    pub parallel: char,
    pub cost: f64,
}

impl Default for FunctionPlannerHints {
    /// PostgreSQL's defaults for a function in the SQL language.
    fn default() -> Self {
        Self {
            strict: false,
            leakproof: false,
            parallel: 'u',
            cost: 100.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SqlFunctionParameter {
    pub name: Option<String>,
    /// The type as written. PostgreSQL checks its modifiers, then ignores them.
    pub ty: ast::Type,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionVolatility {
    Immutable,
    Stable,
    Volatile,
}

impl FunctionVolatility {
    /// The letter of `pg_proc.provolatile`.
    pub fn letter(self) -> &'static str {
        match self {
            Self::Immutable => "i",
            Self::Stable => "s",
            Self::Volatile => "v",
        }
    }
}

/// The CREATE FUNCTION statement of `parse_result`, whose text is `sql`, or
/// None if the statement is another kind. Errors for a function that
/// tursopg cannot define: only a function in the SQL language, whose body
/// is one SELECT of one expression without FROM, can be inlined where it is
/// called.
fn try_extract_create_function(
    sql: &str,
    parse_result: &ParseResult,
) -> Result<Option<PgCreateFunctionStmt>, ParseError> {
    let Some(NodeRef::CreateFunctionStmt(create)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    crate::create_function::check_create_function(create)?;
    let (schema, name) = match extract_key_columns(create.funcname())?.as_slice() {
        [name] => (None, name.clone()),
        [schema, name] => (Some(schema.clone()), name.clone()),
        names => unreachable!("check_create_function rejects the function name {names:?}"),
    };
    // A call names a function of a schema by the schema and the function in
    // one name, so a dot in either would read as another schema and
    // function. Function names are looked up without regard to case. The
    // schema of a function is looked up by its name as written, where the
    // schema of a table is found without regard to case, so a schema name
    // with an uppercase letter would not be found.
    if name.contains(QUALIFIED_FUNCTION_NAME_SEPARATOR)
        || schema
            .as_deref()
            .is_some_and(|schema| schema.contains(QUALIFIED_FUNCTION_NAME_SEPARATOR))
    {
        return Err(ParseError::not_supported(
            "a dot in the function or schema name of CREATE FUNCTION",
        ));
    }
    if schema
        .iter()
        .chain([&name])
        .any(|name| name.bytes().any(|b| b.is_ascii_uppercase()))
    {
        return Err(ParseError::not_supported(
            "an uppercase letter in the function or schema name of CREATE FUNCTION",
        ));
    }
    let definition = sql_function_definition(create)?;
    Ok(Some(PgCreateFunctionStmt {
        schema,
        name,
        or_replace: create.replace(),
        definition,
        sql: sql.trim().trim_end_matches(';').trim_end().to_string(),
    }))
}

/// The name of the function that the CREATE FUNCTION statement text `sql`
/// defines, without its schema, and what the statement defines. The
/// frontend stores the statement's text and reads the definition back from
/// it.
pub fn parse_sql_function_definition(
    sql: &str,
) -> Result<(String, SqlFunctionDefinition), ParseError> {
    let parse_result = crate::parse(sql)?;
    let Some(NodeRef::CreateFunctionStmt(create)) = crate::first_statement(&parse_result) else {
        return Err(ParseError::internal_error(
            "not a CREATE FUNCTION statement",
        ));
    };
    let name = extract_key_columns(create.funcname())?
        .pop()
        .ok_or_else(|| ParseError::internal_error("a function without a name"))?;
    Ok((name, sql_function_definition(create)?))
}

/// What `create` defines. Gives an internal error for a part of the
/// statement that it cannot read. For the statement of a user,
/// [`crate::create_function::check_create_function`] reports such a part
/// first, with the error of PostgreSQL.
fn sql_function_definition(
    create: View<'_, CreateFunctionStmt>,
) -> Result<SqlFunctionDefinition, ParseError> {
    let parameters = create
        .parameters()
        .iter()
        .map(|parameter| match parameter {
            Some(NodeRef::FunctionParameter(parameter)) => sql_function_parameter(parameter),
            _ => Err(ParseError::internal_error("expected a function parameter")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let return_type = create
        .return_type()
        .ok_or_else(|| ParseError::internal_error("a function without RETURNS"))?;
    let translator = PostgreSQLTranslator::new();
    let return_type = translator.translate_type_name(return_type)?;
    let mut source = None;
    let mut volatility = FunctionVolatility::Volatile;
    let mut hints = FunctionPlannerHints::default();
    for option in create.options() {
        let Some(NodeRef::DefElem(option)) = option else {
            continue;
        };
        match option.defname().unwrap_or_default() {
            "as" => source = Some(function_source(option)?),
            "volatility" => {
                volatility = match def_elem_string_val(option).as_deref() {
                    Some("immutable") => FunctionVolatility::Immutable,
                    Some("stable") => FunctionVolatility::Stable,
                    _ => FunctionVolatility::Volatile,
                }
            }
            "strict" => hints.strict = extract_def_elem_bool(option),
            "leakproof" => hints.leakproof = extract_def_elem_bool(option),
            "parallel" => {
                hints.parallel = match def_elem_string_val(option).as_deref() {
                    Some("safe") => 's',
                    Some("restricted") => 'r',
                    _ => 'u',
                }
            }
            "cost" => {
                hints.cost = match option.arg() {
                    Some(NodeRef::Integer(integer)) => f64::from(integer.ival()),
                    Some(NodeRef::Float(float)) => float.fval().parse().map_err(|_| {
                        ParseError::sqlstate(
                            ERRCODE_FEATURE_NOT_SUPPORTED,
                            format!("invalid number: {}", float.fval()),
                        )
                    })?,
                    _ => return Err(ParseError::internal_error("COST requires a number")),
                }
            }
            _ => {}
        }
    }
    let source = source.ok_or_else(|| ParseError::internal_error("a function without a body"))?;
    let body = translator.translate_function_body(&source)?;
    Ok(SqlFunctionDefinition {
        parameters,
        return_type,
        volatility,
        source,
        body,
        hints,
    })
}

fn sql_function_parameter(
    parameter: View<'_, FunctionParameter>,
) -> Result<SqlFunctionParameter, ParseError> {
    let type_name = parameter
        .arg_type()
        .ok_or_else(|| ParseError::internal_error("function parameter has no type"))?;
    Ok(SqlFunctionParameter {
        name: parameter
            .name()
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        ty: PostgreSQLTranslator::new().translate_type_name(type_name)?,
    })
}

/// The body in the AS clause of CREATE FUNCTION.
fn function_source(option: View<'_, DefElem>) -> Result<String, ParseError> {
    let Some(NodeRef::List(list)) = option.arg() else {
        return Err(ParseError::internal_error("function body is not text"));
    };
    match (list.items().len(), list.items().first()) {
        (1, Some(Some(NodeRef::String(source)))) => Ok(source.sval().to_string()),
        _ => Err(ParseError::not_supported("a function in an object file")),
    }
}

/// A DROP FUNCTION statement.
#[derive(Debug, Clone)]
pub struct PgDropFunctionStmt {
    pub functions: Vec<PgFunctionTarget>,
    pub if_exists: bool,
    pub cascade: bool,
}

/// A function that DROP FUNCTION or COMMENT ON FUNCTION names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgFunctionTarget {
    /// The schema the statement names, None when it names none.
    pub schema: Option<String>,
    pub name: String,
    /// The types of the arguments the statement lists, as it names them,
    /// None when it has no list, as in `DROP FUNCTION f`.
    pub argument_types: Option<Vec<ast::Type>>,
}

/// Extracts a DROP FUNCTION statement.
fn try_extract_drop_function(
    parse_result: &ParseResult,
) -> Result<Option<PgDropFunctionStmt>, ParseError> {
    use pg_ast::ObjectType;

    let Some(NodeRef::DropStmt(drop)) = crate::first_statement(parse_result) else {
        return Ok(None);
    };
    if drop.remove_type() != ObjectType::ObjectFunction {
        return Ok(None);
    }
    let functions = drop
        .objects()
        .iter()
        .map(|object| {
            let Some(NodeRef::ObjectWithArgs(function)) = object else {
                return Err(ParseError::internal_error("expected a function name"));
            };
            function_target(function)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(PgDropFunctionStmt {
        functions,
        if_exists: drop.missing_ok(),
        cascade: drop.behavior() == pg_ast::DropBehavior::DropCascade,
    }))
}

/// The function that `function` names in DROP FUNCTION or COMMENT ON
/// FUNCTION.
fn function_target(function: View<'_, ObjectWithArgs>) -> Result<PgFunctionTarget, ParseError> {
    let (schema, name) = match extract_key_columns(function.objname())?.as_slice() {
        [name] => (None, name.clone()),
        [schema, name] => (Some(schema.clone()), name.clone()),
        _ => return Err(ParseError::not_supported("a function name with a database")),
    };
    let argument_types = if function.args_unspecified() {
        None
    } else {
        Some(
            function
                .objargs()
                .iter()
                .map(|argument| match argument {
                    Some(NodeRef::TypeName(type_name)) => {
                        PostgreSQLTranslator::new().translate_type_name(type_name)
                    }
                    _ => Err(ParseError::internal_error("expected a type name")),
                })
                .collect::<Result<Vec<_>, _>>()?,
        )
    };
    Ok(PgFunctionTarget {
        schema,
        name,
        argument_types,
    })
}

fn copy_string_option(def: View<'_, DefElem>) -> Result<String, ParseError> {
    def_elem_string_val(def).ok_or_else(|| {
        ParseError::sqlstate(
            ERRCODE_FEATURE_NOT_SUPPORTED,
            format!(
                "COPY {} requires a string argument",
                def.defname().unwrap_or_default().to_uppercase()
            ),
        )
    })
}

/// Parse a SQL referential action string to an AST RefAct.
fn parse_ref_act(action: &str) -> Option<ast::RefAct> {
    match action.to_uppercase().as_str() {
        "CASCADE" => Some(ast::RefAct::Cascade),
        "SET NULL" => Some(ast::RefAct::SetNull),
        "SET DEFAULT" => Some(ast::RefAct::SetDefault),
        "RESTRICT" => Some(ast::RefAct::Restrict),
        "NO ACTION" => Some(ast::RefAct::NoAction),
        _ => None,
    }
}

/// Deparse a PG expression node into a SQL string.
/// Handles literals, column refs, comparisons, boolean ops, and function calls.
fn deparse_default_expr(node: Option<NodeRef<'_>>) -> Option<String> {
    match node {
        Some(NodeRef::Integer(i)) => Some(i.ival().to_string()),
        Some(NodeRef::Float(f)) => Some(f.fval().to_string()),
        Some(NodeRef::String(s)) => Some(format!("'{}'", s.sval().replace('\'', "''"))),
        Some(NodeRef::AConst(a_const)) => {
            if let Some(val) = a_const.val() {
                match val {
                    Val::Ival(i) => Some(i.to_string()),
                    Val::Fval(f) => Some(f.to_string()),
                    Val::Sval(s) => Some(format!("'{}'", s.replace('\'', "''"))),
                    Val::Bsval(s) => Some(format!("'{s}'")),
                    Val::Boolval(b) => Some(if b { "1" } else { "0" }.to_string()),
                }
            } else if a_const.isnull() {
                Some("NULL".to_string())
            } else {
                None
            }
        }
        Some(NodeRef::ColumnRef(col_ref)) => {
            let parts: Vec<String> = col_ref
                .fields()
                .iter()
                .filter_map(|f| match f {
                    Some(NodeRef::String(s)) => Some(s.sval().to_string()),
                    _ => None,
                })
                .collect();
            Some(parts.join("."))
        }
        Some(NodeRef::AExpr(a_expr)) => {
            let op = a_expr.name().iter().rev().find_map(|n| match n {
                Some(NodeRef::String(s)) => Some(s.sval().to_string()),
                _ => None,
            })?;
            let left = deparse_default_expr(a_expr.lexpr())?;
            let right = deparse_default_expr(a_expr.rexpr())?;
            Some(format!("{left} {op} {right}"))
        }
        Some(NodeRef::BoolExpr(bool_expr)) => {
            use pg_ast::BoolExprType;
            let parts: Vec<String> = bool_expr
                .args()
                .iter()
                .filter_map(deparse_default_expr)
                .collect();
            match bool_expr.boolop() {
                BoolExprType::AndExpr => Some(parts.join(" AND ")),
                BoolExprType::OrExpr => Some(parts.join(" OR ")),
                BoolExprType::NotExpr => parts.first().map(|p| format!("NOT {p}")),
            }
        }
        Some(NodeRef::FuncCall(func_call)) => {
            let name: Vec<String> = func_call
                .funcname()
                .iter()
                .filter_map(|n| match n {
                    Some(NodeRef::String(s)) => Some(s.sval().to_string()),
                    _ => None,
                })
                .collect();
            let func_name = name.join(".");
            // Strip pg_catalog schema prefix — functions are registered
            // without it.
            let func_name = func_name.strip_prefix("pg_catalog.").unwrap_or(&func_name);
            let args: Vec<String> = func_call
                .args()
                .iter()
                .filter_map(deparse_default_expr)
                .collect();
            Some(format!("{func_name}({args})", args = args.join(", ")))
        }
        Some(NodeRef::SqlvalueFunction(svf)) => {
            use pg_ast::SqlValueFunctionOp;
            match svf.op() {
                SqlValueFunctionOp::SvfopCurrentTimestamp
                | SqlValueFunctionOp::SvfopLocaltimestamp => {
                    Some("strftime('%Y-%m-%d %H:%M:%f', 'now')".to_string())
                }
                SqlValueFunctionOp::SvfopCurrentDate => Some("CURRENT_DATE".to_string()),

                SqlValueFunctionOp::SvfopCurrentTime
                | SqlValueFunctionOp::SvfopCurrentTimeN
                | SqlValueFunctionOp::SvfopLocaltime
                | SqlValueFunctionOp::SvfopLocaltimeN => Some("CURRENT_TIME".to_string()),
                _ => None,
            }
        }
        Some(NodeRef::TypeCast(type_cast)) => {
            // Handle DEFAULT expressions with type casts like '0'::integer
            deparse_default_expr(type_cast.arg())
        }
        _ => None,
    }
}

fn function_call(name: &str, args: Vec<ast::Expr>) -> ast::Expr {
    ast::Expr::FunctionCall {
        name: exact_name(name),
        distinctness: None,
        args: args.into_iter().map(Box::new).collect(),
        order_by: vec![],
        within_group: vec![],
        filter_over: ast::FunctionTail {
            filter_clause: None,
            over_clause: None,
        },
        schema_expr: Default::default(),
    }
}

fn exact_name(name: impl Into<String>) -> ast::Name {
    ast::Name::exact(name.into())
}

/// Converts a CamelCase identifier to UPPER CASE SQL keywords.
/// e.g. "CreateExtension" → "CREATE EXTENSION", "AlterRole" → "ALTER ROLE"
fn camel_to_sql(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        if ch.is_uppercase() && !result.is_empty() {
            result.push(' ');
        }
        result.push(ch.to_ascii_uppercase());
    }
    result
}

/// The workaround for a statement that tursopg refuses, if one keeps the
/// results of queries the same.
fn unsupported_statement_hint(node: &NodeRef) -> Option<&'static str> {
    match node {
        NodeRef::VacuumStmt(_)
        | NodeRef::CheckPointStmt(_)
        | NodeRef::ReindexStmt(_)
        | NodeRef::ClusterStmt(_) => {
            Some("Remove this statement; it does not change the results of queries.")
        }
        NodeRef::PrepareStmt(_) | NodeRef::ExecuteStmt(_) | NodeRef::DeallocateStmt(_) => Some(
            "Use the prepared statements of your driver (the extended query protocol) instead.",
        ),
        _ => None,
    }
}

/// The error for a FROM item that is not a table, join, subquery or function.
fn unsupported_from_item(node: Option<NodeRef<'_>>) -> ParseError {
    match node {
        // FIXME(pg-xml): tursopg has no type xml and no XMLTABLE.
        Some(NodeRef::RangeTableFunc(_)) => ParseError::not_supported("XMLTABLE"),
        // FIXME(pg-json-table): tursopg has no table function of a JSON path.
        Some(NodeRef::JsonTable(_)) => ParseError::not_supported("JSON_TABLE"),
        // FIXME(pg-tablesample): core cannot scan a sample of a table's pages.
        Some(NodeRef::RangeTableSample(_)) => ParseError::not_supported("TABLESAMPLE"),
        other => unreachable!("the grammar gives no FROM item {}", parse_node_name(other)),
    }
}

/// `node`, an element of a list of expressions. A NULL element gets the error
/// that [PostgreSQLTranslator::translate_expr] gives for a node of no kind.
fn expression_node(node: Option<NodeRef<'_>>) -> Result<NodeRef<'_>, ParseError> {
    node.ok_or_else(|| {
        ParseError::not_supported(format!(
            "an expression of the kind {}",
            parse_node_name(None)
        ))
    })
}

/// The kind name of a parse node, such as `GroupingSet`, for an error message.
fn parse_node_name(node: Option<NodeRef<'_>>) -> String {
    let Some(node) = node else {
        return "(none)".to_string();
    };
    let debug = format!("{node:?}");
    debug.split('(').next().unwrap_or("unknown").to_string()
}

/// Returns a human-readable SQL name for a `NodeRef` statement type.
/// Strips the "Stmt" suffix and converts CamelCase → "CREATE EXTENSION" etc.
fn node_ref_name(node: &NodeRef) -> String {
    if let NodeRef::CreateTrigStmt(_) = node {
        return "CREATE TRIGGER".to_string();
    }
    let debug = format!("{node:?}");
    let variant = debug.split('(').next().unwrap_or("unknown");
    camel_to_sql(variant.trim_end_matches("Stmt"))
}

/// Returns a human-readable name for an `AlterTableType` variant.
/// Strips the "At" prefix and converts CamelCase → SQL words.
fn alter_subtype_name(subtype: pg_ast::AlterTableType) -> String {
    let debug = format!("{subtype:?}");
    let trimmed = debug.strip_prefix("At").unwrap_or(&debug);
    camel_to_sql(trimmed)
}

/// Returns a human-readable name for a `DROP` object type.
/// Strips the "Object" prefix and uppercases.
fn drop_object_type_name(obj_type: pg_ast::ObjectType) -> String {
    let debug = format!("{obj_type:?}");
    debug
        .strip_prefix("Object")
        .unwrap_or(&debug)
        .to_ascii_uppercase()
}

/// How a rename of `object_type` is written, such as `ALTER ROLE ... RENAME`.
fn renamed_object_name(object_type: pg_ast::ObjectType) -> String {
    use pg_ast::ObjectType;
    match object_type {
        ObjectType::ObjectTabconstraint => "ALTER TABLE ... RENAME CONSTRAINT".to_string(),
        ObjectType::ObjectMatview => "ALTER MATERIALIZED VIEW ... RENAME".to_string(),
        other => format!("ALTER {} ... RENAME", drop_object_type_name(other)),
    }
}

fn reject_constraint_attributes(constraint: View<'_, Constraint>) -> Result<(), ParseError> {
    use pg_ast::ConstrType;

    let contype = constraint.contype();
    // FIXME(pg-ri-triggers): PostgreSQL checks a DEFERRABLE key at COMMIT, names the key
    // that fails and rolls back. Core counts deferred violations without the key, and a
    // failed COMMIT keeps the transaction open. A queue of key checks run at COMMIT replaces this.
    if constraint.deferrable()
        || constraint.initdeferred()
        || matches!(
            contype,
            ConstrType::ConstrAttrDeferrable | ConstrType::ConstrAttrDeferred
        )
    {
        return Err(ParseError::not_supported(
            "a DEFERRABLE / INITIALLY DEFERRED constraint",
        ));
    }
    if constraint
        .pktable()
        .is_some_and(|pktable| !pktable.catalogname().unwrap_or_default().is_empty())
    {
        return Err(ParseError::not_supported(
            "foreign key referencing a table in another database",
        ));
    }
    if !constraint.including().is_empty() {
        return Err(ParseError::not_supported("INCLUDE on a constraint")
            .with_hint("Remove the INCLUDE clause."));
    }
    if (!constraint.options().is_empty() && contype != ConstrType::ConstrIdentity)
        || !constraint.indexspace().unwrap_or_default().is_empty()
    {
        return Err(ParseError::not_supported(
            "WITH (storage parameters) / USING INDEX TABLESPACE on a constraint",
        ));
    }
    if !constraint.indexname().unwrap_or_default().is_empty() {
        return Err(ParseError::not_supported("constraint USING INDEX"));
    }
    if constraint.nulls_not_distinct() {
        return Err(ParseError::not_supported("NULLS NOT DISTINCT"));
    }
    if !constraint.fk_del_set_cols().is_empty() {
        return Err(ParseError::not_supported(
            "ON DELETE SET NULL / SET DEFAULT with a column list",
        ));
    }
    // FIXME(pg-ri-triggers): MATCH FULL refuses a key with some NULL and some non-NULL
    // columns (RI_FKey_check, RI_Initial_Check). A core foreign key has no match type and
    // skips a key with any NULL column. A match type in the key and its checks replaces this.
    if !matches!(constraint.fk_matchtype(), 0 | b's') {
        let error = ParseError::not_supported("a MATCH FULL / MATCH PARTIAL foreign key");
        return Err(if constraint.fk_matchtype() == b'f' {
            error.with_hint("Use MATCH SIMPLE and add a CHECK that the referencing columns are all NULL or all non-NULL, such as CHECK ((a IS NULL) = (b IS NULL)).")
        } else {
            error
        });
    }
    if constraint.is_no_inherit() {
        return Err(
            ParseError::not_supported("a NO INHERIT constraint").with_hint("Remove NO INHERIT.")
        );
    }
    // FIXME(pg-constraint): pg_constraint.conenforced and convalidated. A NOT ENFORCED
    // constraint is never checked, and a NOT VALID one skips the existing rows until
    // VALIDATE CONSTRAINT. The schema has no such state; stored state that the checks read
    // replaces these refusals.
    if !constraint.is_enforced()
        && matches!(contype, ConstrType::ConstrCheck | ConstrType::ConstrForeign)
    {
        return Err(ParseError::not_supported("a NOT ENFORCED constraint"));
    }
    if constraint.skip_validation() {
        return Err(ParseError::not_supported("a NOT VALID constraint"));
    }
    if constraint.without_overlaps() {
        return Err(ParseError::not_supported("WITHOUT OVERLAPS"));
    }
    if constraint.pk_with_period() || constraint.fk_with_period() {
        return Err(ParseError::not_supported("PERIOD in a key"));
    }
    Ok(())
}

/// Sets `name` to the name of `constraint`, a NOT NULL constraint of a
/// column, when it has one. `name` is the name that an earlier NOT NULL of
/// the column has. As in PostgreSQL, a column cannot have two NOT NULL
/// constraints with different names.
fn record_not_null_name<'a>(
    name: &mut Option<&'a str>,
    constraint: View<'a, Constraint>,
) -> Result<(), ParseError> {
    let conname = constraint.conname().unwrap_or_default();
    if conname.is_empty() {
        return Ok(());
    }
    if let Some(earlier) = name.filter(|earlier| *earlier != conname) {
        return Err(ParseError::internal_error(format!(
            "conflicting not-null constraint names \"{earlier}\" and \"{conname}\""
        )));
    }
    *name = Some(conname);
    Ok(())
}

fn constr_type_name(contype: pg_ast::ConstrType) -> String {
    use pg_ast::ConstrType;
    match contype {
        ConstrType::ConstrIdentity => "GENERATED ... AS IDENTITY".into(),
        ConstrType::ConstrGenerated => "GENERATED ALWAYS AS (...) STORED".into(),
        ConstrType::ConstrExclusion => "EXCLUDE".into(),
        ConstrType::ConstrCheck => "CHECK".into(),
        ConstrType::ConstrForeign => "REFERENCES".into(),
        ConstrType::ConstrPrimary => "PRIMARY KEY".into(),
        ConstrType::ConstrNotnull => "NOT NULL".into(),
        other => {
            let debug = format!("{other:?}");
            debug
                .strip_prefix("Constr")
                .unwrap_or(&debug)
                .to_ascii_uppercase()
        }
    }
}

/// Refuses a temporary relation (with `what` in the message) and an unlogged one.
fn reject_temporary(relation: View<'_, RangeVar>, what: &str) -> Result<(), ParseError> {
    if relation.relpersistence() == b't' {
        return Err(ParseError::not_supported(what));
    }
    // FIXME(pg-unlogged): Turso writes every relation to the WAL, so an unlogged relation
    // would be permanent with a wrong pg_class row. Unlogged storage replaces this refusal.
    if relation.relpersistence() == b'u' {
        return Err(ParseError::not_supported("an UNLOGGED relation"));
    }
    Ok(())
}

fn reject_table_storage_clauses(
    options: ListRef<'_>,
    tablespace: &str,
    access_method: &str,
) -> Result<(), ParseError> {
    if !options.is_empty() {
        return Err(ParseError::not_supported("WITH (storage parameters)")
            .with_hint("Remove the WITH clause."));
    }
    if !tablespace.is_empty() {
        return Err(
            ParseError::not_supported("TABLESPACE").with_hint("Remove the TABLESPACE clause.")
        );
    }
    if !access_method.is_empty() && !access_method.eq_ignore_ascii_case("heap") {
        return Err(
            ParseError::not_supported(format!("table access method {access_method}"))
                .with_hint("Remove the USING clause."),
        );
    }
    Ok(())
}

/// The COLLATE name of a column definition, as written.
fn column_collation(
    col_def: View<'_, ColumnDef>,
) -> Result<Option<ast::NamedColumnConstraint>, ParseError> {
    let Some(collate) = col_def.coll_clause() else {
        return Ok(None);
    };
    Ok(Some(ast::NamedColumnConstraint {
        name: None,
        constraint: ast::ColumnConstraint::Collate {
            collation_name: collation_name(collate.collname())?,
        },
    }))
}

/// Refuses a string constant as an index key, as PostgreSQL does. SQLite would read it as
/// a column name.
fn reject_string_constant_index_key(key: NodeRef<'_>) -> Result<(), ParseError> {
    use pg_ast::view::a_const::Val;
    // FIXME(pg-catalog): PostgreSQL finds no btree operator class for type unknown. A lookup
    // of the key type's operator class replaces this syntax check.
    if matches!(key, NodeRef::AConst(constant) if matches!(constant.val(), Some(Val::Sval(_)))) {
        return Err(ParseError::sqlstate(
            ERRCODE_UNDEFINED_OBJECT,
            "data type unknown has no default operator class for access method \"btree\"",
        )
        .with_hint(
            "You must specify an operator class for the index or define a default operator \
             class for the data type.",
        ));
    }
    Ok(())
}

fn reject_index_elem_clauses(elem: View<'_, IndexElem>, context: &str) -> Result<(), ParseError> {
    if !elem.opclass().is_empty() || !elem.opclassopts().is_empty() {
        return Err(
            ParseError::not_supported(format!("an operator class in {context}"))
                .with_hint("Remove the operator class."),
        );
    }
    Ok(())
}

fn reject_into_clause(
    into_clause: View<'_, IntoClause>,
    relation: View<'_, RangeVar>,
    label: &str,
) -> Result<(), ParseError> {
    reject_temporary(relation, &format!("{label} with a temporary table"))?;
    reject_table_storage_clauses(
        into_clause.options(),
        into_clause.table_space_name().unwrap_or_default(),
        into_clause.access_method().unwrap_or_default(),
    )?;
    if matches!(
        into_clause.on_commit(),
        pg_ast::OnCommitAction::OncommitDeleteRows | pg_ast::OnCommitAction::OncommitDrop
    ) {
        return Err(ParseError::not_supported("ON COMMIT DELETE ROWS / DROP"));
    }
    Ok(())
}

/// ORDER BY and GROUP BY read an integer constant as a position in the select
/// list, so with no columns PostgreSQL rejects every such position.
fn reject_positions_in_empty_select_list(select: View<'_, SelectStmt>) -> Result<(), ParseError> {
    let order_by = select.sort_clause().iter().filter_map(|item| match item {
        Some(NodeRef::SortBy(sort_by)) => sort_by.node(),
        _ => None,
    });
    let items = order_by
        .map(|item| ("ORDER BY", Some(item)))
        .chain(select.group_clause().iter().map(|item| ("GROUP BY", item)));
    for (clause, item) in items {
        if let Some(Val::Ival(position)) = constant(item) {
            return Err(ParseError::sqlstate(
                ERRCODE_INVALID_COLUMN_REFERENCE,
                format!("{clause} position {position} is not in select list"),
            ));
        }
    }
    Ok(())
}

fn is_set_operation(stmt: View<'_, SelectStmt>) -> bool {
    use pg_ast::SetOperation;
    !matches!(stmt.op(), SetOperation::SetopNone)
}

/// Whether `stmt` is a VALUES list and not a SELECT.
fn is_values(stmt: View<'_, SelectStmt>) -> bool {
    !stmt.values_lists().is_empty() && stmt.target_list().is_empty()
}

fn has_own_select_clauses(stmt: View<'_, SelectStmt>) -> bool {
    !stmt.sort_clause().is_empty()
        || stmt.limit_count().is_some()
        || stmt.limit_offset().is_some()
        || stmt.with_clause().is_some()
        || !stmt.locking_clause().is_empty()
}

fn compound_operator(stmt: View<'_, SelectStmt>) -> Result<ast::CompoundOperator, ParseError> {
    use pg_ast::SetOperation;
    match (stmt.op(), stmt.all()) {
        (SetOperation::SetopUnion, true) => Ok(ast::CompoundOperator::UnionAll),
        (SetOperation::SetopUnion, false) => Ok(ast::CompoundOperator::Union),
        (SetOperation::SetopIntersect, false) => Ok(ast::CompoundOperator::Intersect),
        (SetOperation::SetopExcept, false) => Ok(ast::CompoundOperator::Except),
        (SetOperation::SetopIntersect | SetOperation::SetopExcept, true) => {
            Err(ParseError::not_supported("INTERSECT ALL / EXCEPT ALL"))
        }
        (other, _) => unreachable!("a set operation of the grammar is not {other:?}"),
    }
}

fn reject_column_aliases(alias: Option<View<'_, Alias>>, what: &str) -> Result<(), ParseError> {
    if alias.as_ref().is_some_and(|a| !a.colnames().is_empty()) {
        let error = ParseError::not_supported(format!("a column alias list on {what}"));
        return Err(if what == "a table" {
            error.with_hint(
                "Rename the columns with AS in a subquery: (SELECT a AS p, ... FROM t) AS x.",
            )
        } else {
            error
        });
    }
    Ok(())
}

/// The value of a constant, or None for NULL and for any other node.
fn constant(node: Option<NodeRef<'_>>) -> Option<Val<'_>> {
    match node {
        Some(NodeRef::AConst(constant)) => constant.val(),
        _ => None,
    }
}

/// The text of a String node, or None for any other node.
pub(crate) fn string_value(node: NodeRef<'_>) -> Option<&str> {
    match node {
        NodeRef::String(string) => Some(string.sval()),
        _ => None,
    }
}

/// A function call's name as written. A qualified call is named `schema.function`, and
/// [split_function_name] splits it again.
fn function_name(names: ListRef<'_>) -> Result<String, ParseError> {
    let names = extract_key_columns(names)?;
    let (schema, name) = match names.as_slice() {
        [name] => (None, name),
        [schema, name] => (Some(schema), name),
        [] => return Err(ParseError::internal_error("missing function name")),
        [_, _, _] => return Err(ParseError::not_supported("a cross-database reference")),
        _ => {
            return Err(ParseError::syntax_error(format!(
                "improper qualified name (too many dotted names): {}",
                names.join(".")
            )))
        }
    };
    let has_separator = |part: &String| part.contains(QUALIFIED_FUNCTION_NAME_SEPARATOR);
    if has_separator(name) || schema.is_some_and(has_separator) {
        // FIXME(pg-search-path): a dot in a quoted name would read as a schema separator.
        // A schema field in `ast::Expr::FunctionCall` replaces this refusal.
        return Err(ParseError::not_supported(format!(
            "the function name {}, which has a dot in one part,",
            names.join(".")
        )));
    }
    Ok(match schema {
        Some(schema) => qualified_function_name(schema, name),
        None => name.clone(),
    })
}

const QUALIFIED_FUNCTION_NAME_SEPARATOR: char = '.';

/// The name that a call of function `name` of schema `schema` has in the
/// translated statement.
pub fn qualified_function_name(schema: &str, name: &str) -> String {
    format!("{schema}{QUALIFIED_FUNCTION_NAME_SEPARATOR}{name}")
}

/// The schema and the function that the function name `name` of a
/// translated statement stands for. The schema is None for a name that was
/// written without one.
pub fn split_function_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once(QUALIFIED_FUNCTION_NAME_SEPARATOR) {
        Some((schema, name)) => (Some(schema), name),
        None => (None, name),
    }
}

/// An operator name as written: `+`, or the parts of `OPERATOR(pg_catalog.+)`.
fn operator_name(names: ListRef<'_>) -> Result<ast::OperatorName, ParseError> {
    let names = extract_key_columns(names)?;
    match names.as_slice() {
        [name] => Ok(ast::OperatorName::unqualified(name.clone())),
        [schema, name] => Ok(ast::OperatorName {
            schema: Some(schema.clone()),
            name: name.clone(),
        }),
        [] => Err(ParseError::internal_error("missing operator name")),
        [_, _, _] => Err(ParseError::not_supported("a cross-database reference")),
        _ => Err(ParseError::syntax_error(format!(
            "improper qualified name (too many dotted names): {}",
            names.join(".")
        ))),
    }
}

/// The name of a collation as the statement writes it, without a schema.
fn collation_name(names: ListRef<'_>) -> Result<ast::Name, ParseError> {
    let names = extract_key_columns(names)?;
    match names.as_slice() {
        [name] => Ok(exact_name(name.clone())),
        [schema, name] if is_pg_catalog(schema) => Ok(exact_name(name.clone())),
        [schema, name] => {
            // FIXME(pg-search-path): all collations are in pg_catalog, and `ast::Expr::Collate` has
            // no schema. A schema in the node and a lookup with it replace this refusal.
            Err(ParseError::not_supported(format!(
                "the collation name {schema}.{name}, which names a schema other than pg_catalog,"
            )))
        }
        [] => Err(ParseError::internal_error("missing collation name")),
        _ => Err(ParseError::not_supported("a cross-database reference")),
    }
}

/// Refuses `t.*` where PostgreSQL expands it to one value per column of `t`.
// FIXME(pg-row-expansion): the AST has no node that the binder expands into the columns.
fn refuse_star_to_expand(node: Option<NodeRef<'_>>, place: &str) -> Result<(), ParseError> {
    let ends_in_star = |nodes: ListRef<'_>| matches!(nodes.last(), Some(Some(NodeRef::AStar(_))));
    let is_star = match node {
        Some(NodeRef::ColumnRef(column)) => ends_in_star(column.fields()),
        Some(NodeRef::AIndirection(indirection)) => ends_in_star(indirection.indirection()),
        _ => false,
    };
    if is_star {
        return Err(ParseError::not_supported(format!(".* in {place}")));
    }
    Ok(())
}

/// Wraps `node` in `ast::Expr::Unresolved`, which the typer replaces with a typed node.
fn unresolved(node: ast::Unresolved) -> ast::Expr {
    ast::Expr::Unresolved(Box::new(node))
}

/// `base[..][..]`, or `base` when it has no subscripts.
fn subscripted(base: ast::Expr, indices: Vec<ast::SubscriptIndex>) -> ast::Expr {
    if indices.is_empty() {
        return base;
    }
    unresolved(ast::Unresolved::Subscript { base, indices })
}

/// Whether a call has VARIADIC, `*`, DISTINCT, ORDER BY, WITHIN GROUP, FILTER or OVER.
fn function_call_is_decorated(func_call: View<'_, FuncCall>) -> bool {
    func_call.func_variadic()
        || func_call.agg_star()
        || func_call.agg_distinct()
        || func_call.agg_filter().is_some()
        || !func_call.agg_order().is_empty()
        || func_call.agg_within_group()
        || func_call.over().is_some()
}

/// The one expression of `source`, a SELECT with one expression and no other clause.
/// The expression is the node of the tree that comes with it, a copy of the parse's arena.
fn selected_value(source: &str) -> Result<(pg_ast::Ast, pg_ast::NodeId), ParseError> {
    let unsupported =
        || ParseError::not_supported("a function body that is not one SELECT of one expression");
    let parse_result = crate::parse(source)?;
    let statements: Vec<_> = parse_result.statements().collect();
    let [statement] = statements.as_slice() else {
        return Err(unsupported());
    };
    let Some(NodeRef::SelectStmt(select)) = statement.stmt() else {
        return Err(unsupported());
    };
    if !crate::policy_condition::is_one_value(select) {
        return Err(unsupported());
    }
    let targets: Vec<_> = select.target_list().iter().collect();
    let &[target] = targets.as_slice() else {
        unreachable!("is_one_value checks that the SELECT has one target");
    };
    if is_bare_star(target) {
        return Err(unsupported());
    }
    let Some(NodeRef::ResTarget(target)) = target else {
        return Err(unsupported());
    };
    let value = target.val().ok_or_else(unsupported)?;
    Ok((value.ast().clone(), value.id()))
}

// Trees that the translator builds. A few statements are translated as a
// tree that their text does not write: the statement with a part moved,
// added or removed. pg_query's trees are values that the translator copies
// and changes. A parse here is an arena that it only reads, so such a tree
// is built in a copy of the arena, where the ids of the parse name the same
// nodes (PG_PARSER_PORT.md, "Trees the translator builds").

/// The node `id` of `tree`, which holds it: a node of the parse that `tree`
/// copies, or one added to it.
pub(crate) fn built<T: pg_ast::NodeKind>(
    tree: &pg_ast::Ast,
    id: pg_ast::Id<T>,
) -> Result<View<'_, T>, ParseError> {
    View::new(tree, id).ok_or_else(|| ParseError::internal_error("a node missing from its tree"))
}

/// The node `id` of `tree`, which holds it, as [built] gives a node of a
/// known kind.
fn built_node(tree: &pg_ast::Ast, id: pg_ast::NodeId) -> Result<NodeRef<'_>, ParseError> {
    tree.view(id)
        .ok_or_else(|| ParseError::internal_error("a node missing from its tree"))
}

// The translator's tests, shared by both translators.
#[cfg(test)]
#[path = "../translator/tests.rs"]
mod tests;
