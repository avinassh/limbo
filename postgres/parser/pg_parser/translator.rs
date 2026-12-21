// PostgreSQL AST to Turso AST translator
//
// This module translates pg_query's PostgreSQL AST into Turso's SQL AST
// representation, handling the semantic differences between PostgreSQL and SQLite.

use crate::functions::{
    datetime_result_type, immutability_of, is_operator_function_of_time, is_system_column, pg_func,
};
use crate::names::{
    extract_key_columns, is_default_schema, is_mangled_name, is_pg_catalog, object_name,
    schema_qualifier, strip_mangled_prefix, unqualified_name,
};
use crate::policy_condition::written_condition;
use crate::role_keyword::RoleKeyword;
use crate::table_functions::table_function;
use crate::ParseError;
use crate::ParseResult;
use pg_ast::view::a_const::Val;
use pg_ast::view::{ListRef, NodeRef, View};
use pg_ast::JoinType as PgJoinType;
use pg_ast::{
    AArrayExpr, AConst, AExpr, AIndirection, Alias, AlterEnumStmt, AlterSeqStmt, AlterTableCmd,
    AlterTableStmt, BoolExpr, BooleanTest, CaseExpr, CoalesceExpr, CollateClause, ColumnDef,
    ColumnRef, CommonTableExpr, Constraint, CreateDomainStmt, CreateEnumStmt, CreateFunctionStmt,
    CreatePolicyStmt, CreateRoleStmt, CreateSeqStmt, CreateStmt, CreateTableAsStmt, DefElem,
    DeleteStmt, DropStmt, ExplainStmt, FuncCall, FunctionParameter, GrantRoleStmt, IndexElem,
    IndexStmt, InsertStmt, IntoClause, JoinExpr, LockStmt, MinMaxExpr, NullTest, ObjectWithArgs,
    OnConflictClause, ParamRef, RangeFunction, RangeSubselect, RangeVar, RenameStmt,
    ReturningClause, RowExpr, SelectStmt, SqlValueFunction, SubLink, TransactionStmt, TruncateStmt,
    TypeCast, TypeName, UpdateStmt, WindowDef, WithClause,
};
use turso_ast as ast;
use turso_ast::GroupBy;
use turso_pg_catalog::errcodes::{
    ERRCODE_DATATYPE_MISMATCH, ERRCODE_DUPLICATE_COLUMN, ERRCODE_DUPLICATE_OBJECT,
    ERRCODE_FEATURE_NOT_SUPPORTED, ERRCODE_GROUPING_ERROR, ERRCODE_INVALID_COLUMN_REFERENCE,
    ERRCODE_INVALID_ESCAPE_SEQUENCE, ERRCODE_INVALID_GRANT_OPERATION, ERRCODE_INVALID_NAME,
    ERRCODE_INVALID_OBJECT_DEFINITION, ERRCODE_INVALID_PARAMETER_VALUE, ERRCODE_INVALID_RECURSION,
    ERRCODE_INVALID_SCHEMA_DEFINITION, ERRCODE_INVALID_USE_OF_ESCAPE_CHARACTER,
    ERRCODE_PROGRAM_LIMIT_EXCEEDED, ERRCODE_RESERVED_NAME, ERRCODE_SYNTAX_ERROR,
    ERRCODE_UNDEFINED_COLUMN, ERRCODE_UNDEFINED_FUNCTION, ERRCODE_UNDEFINED_OBJECT,
    ERRCODE_UNDEFINED_PARAMETER, ERRCODE_UNDEFINED_TABLE, ERRCODE_UNIQUE_VIOLATION,
    ERRCODE_WINDOWING_ERROR, ERRCODE_WRONG_OBJECT_TYPE,
};

#[path = "translator/type_names.rs"]
mod type_names;
use type_names::{cast_target_type, check_type_is_supported, takes_modifier_in_cast};
pub use type_names::{ResolvedTypeName, TypeResolution};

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
    /// The name and number of arguments of each call that the statement
    /// writes with the schema pg_catalog. The translation drops that
    /// schema, so a frontend that knows functions of other schemas checks
    /// these calls.
    pub catalog_qualified_calls: Vec<(String, usize)>,
}

/// The sequence of a serial column of a CREATE TABLE statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialSequence {
    pub column: String,
    /// The schema the sequence is in: the table's.
    pub schema: String,
    /// The sequence's bare name.
    pub name: String,
    /// Whether the name is `<table>_<column>_seq`, the one the statement's
    /// text implies. A table whose sequence is named otherwise has to be
    /// stored as text that names the sequence.
    pub has_default_name: bool,
    options: SequenceOptions,
}

/// Whether a schema, by name, has a relation of a name.
type RelationNameCheck = Box<dyn Fn(&str, &str) -> bool>;

/// Whether a function name, called with no arguments, resolves to a function
/// that is neither an aggregate nor a window function.
type ScalarFunctionCheck = Box<dyn Fn(&str) -> bool>;

/// Says whether the type with this name takes no modifier: its `typmodin` in
/// `pg_type` is 0.
type TypeModifierCheck = Box<dyn Fn(&str, &[i64]) -> Result<(), ParseError>>;
type InternalFunctionCheck = Box<dyn Fn(&str) -> bool>;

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
    translating_index: std::cell::Cell<bool>,
    /// Set while a CREATE TABLE or ALTER TABLE statement is being translated.
    translating_table_definition: std::cell::Cell<bool>,
    /// `TranslateResult::chosen_constraint_names` of the translation.
    chosen_constraint_names: std::cell::RefCell<Vec<(usize, String)>>,
    /// `TranslateResult::catalog_qualified_calls` of the translation.
    catalog_qualified_calls: std::cell::RefCell<Vec<(String, usize)>>,
    /// None when nothing is known about the schema, as in tests.
    relation_name_is_taken: Option<RelationNameCheck>,
    /// None when nothing is known about the functions, as when a table
    /// stored in the schema is translated again.
    is_scalar_function: Option<ScalarFunctionCheck>,
    /// None when nothing is known about the types, as in tests.
    type_modifier_check: Option<TypeModifierCheck>,
    /// None when nothing is known about the functions, as in tests.
    is_internal_function: Option<InternalFunctionCheck>,
    /// Table name in scope while a generation expression is being translated.
    generation_expression_table: std::cell::RefCell<Option<String>>,
    /// Generated columns already present in the table, used for ADD COLUMN validation.
    existing_generated_columns: Vec<String>,
    type_naming: type_names::TypeNaming,
    /// None when nothing is known about the schema, as in tests.
    constraint_name_use: Option<ConstraintNameCheck>,
    /// Whether the translator refuses a UNIQUE constraint that names a column
    /// twice.
    refuses_repeated_unique_column: bool,
    /// The declared type of each parameter, by position.
    parameter_types: Vec<ast::Type>,
}

/// PostgreSQL keeps one index for a PRIMARY KEY and a UNIQUE constraint on
/// exactly the same columns, in the same order, so such a UNIQUE constraint
/// is dropped. The key takes the name of the dropped constraint when it has
/// none, as PostgreSQL does.
fn merge_unique_with_primary_key(
    columns: &mut [ast::ColumnDefinition],
    constraints: &mut Vec<ast::NamedTableConstraint>,
) {
    let key = constraints
        .iter()
        .find_map(|c| match &c.constraint {
            ast::TableConstraint::PrimaryKey { columns, .. } => Some(
                columns
                    .iter()
                    .filter_map(|c| match c.expr.as_ref() {
                        ast::Expr::Id(name) => Some(name.as_str().to_string()),
                        _ => None,
                    })
                    .collect::<Vec<String>>(),
            ),
            _ => None,
        })
        .or_else(|| {
            columns.iter().find_map(|col| {
                col.constraints
                    .iter()
                    .any(|c| matches!(c.constraint, ast::ColumnConstraint::PrimaryKey { .. }))
                    .then(|| vec![col.col_name.as_str().to_string()])
            })
        });
    let Some(key) = key else { return };
    let key: Vec<&str> = key.iter().map(String::as_str).collect();
    let mut dropped_name = None;
    constraints.retain(|c| match &c.constraint {
        ast::TableConstraint::Unique { columns, .. } => {
            let unique: Vec<&str> = columns
                .iter()
                .filter_map(|c| match c.expr.as_ref() {
                    ast::Expr::Id(name) => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            if unique != key {
                return true;
            }
            dropped_name = dropped_name.take().or_else(|| c.name.clone());
            false
        }
        _ => true,
    });
    if let [only] = key.as_slice() {
        for col in columns
            .iter_mut()
            .filter(|col| col.col_name.as_str() == *only)
        {
            col.constraints.retain(|c| {
                if !matches!(c.constraint, ast::ColumnConstraint::Unique(_)) {
                    return true;
                }
                dropped_name = dropped_name.take().or_else(|| c.name.clone());
                false
            });
        }
    }
    let Some(dropped_name) = dropped_name else {
        return;
    };
    if let Some(key) = constraints
        .iter_mut()
        .find(|c| matches!(c.constraint, ast::TableConstraint::PrimaryKey { .. }))
    {
        if key.name.is_none() {
            key.name = Some(dropped_name);
        }
        return;
    }
    for col in columns.iter_mut() {
        for c in col.constraints.iter_mut() {
            if matches!(c.constraint, ast::ColumnConstraint::PrimaryKey { .. }) && c.name.is_none()
            {
                c.name = Some(dropped_name.clone());
            }
        }
    }
}

impl PostgreSQLTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    /// A translator that gives the parameter `$n` the declared type
    /// `types[n - 1]`, when there is one. Each type is named as the type
    /// registry names it, such as `int4`, not `integer`.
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

    /// A translator that rejects `f(*)` when `is_scalar(f)` says that `f`,
    /// called with no arguments, is neither an aggregate nor a window
    /// function, as PostgreSQL does.
    ///
    /// Only statements that a client sends are checked: a table that an
    /// older version stored with such a call is translated again when its
    /// schema loads, and has to keep loading.
    pub fn with_scalar_function_check(
        mut self,
        is_scalar: impl Fn(&str) -> bool + 'static,
    ) -> Self {
        self.is_scalar_function = Some(Box::new(is_scalar));
        self
    }

    /// A translator that fails with 42883, as PostgreSQL does, for a call of
    /// a name that `is_internal(name)` says is the internal source of a
    /// function and not a name of one: the frontend runs the function under
    /// that name, which a statement does not write.
    pub fn with_internal_function_check(
        mut self,
        is_internal: impl Fn(&str) -> bool + 'static,
    ) -> Self {
        self.is_internal_function = Some(Box::new(is_internal));
        self
    }

    /// A translator that fails with 42601, as PostgreSQL does, when a type
    /// that `takes_no_modifier(name)` says has no `typmodin` is written with a
    /// modifier. For any other type, a modifier is refused as not supported.
    pub fn with_type_modifier_check(
        mut self,
        check: impl Fn(&str, &[i64]) -> Result<(), ParseError> + 'static,
    ) -> Self {
        self.type_modifier_check = Some(Box::new(check));
        self
    }

    /// Fails when the type `pg_type` does not allow the modifiers written
    /// after it.
    fn check_type_modifiers(&self, pg_type: &str, typmods: &[i64]) -> Result<(), ParseError> {
        match &self.type_modifier_check {
            Some(check) if !typmods.is_empty() => check(pg_type, typmods),
            _ => Ok(()),
        }
    }

    fn map_column_type(&self, pg_type: &str, typmods: &[i64]) -> Result<PgTypeMapping, ParseError> {
        let mapping = map_pg_type(pg_type, typmods).ok_or_else(|| {
            ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                format!("unsupported PostgreSQL type: {pg_type}"),
            )
        })?;
        if !typmods.is_empty() && mapping.type_params.is_empty() {
            return Err(ParseError::not_supported(format!(
                "a type modifier on {pg_type}"
            )));
        }
        check_array_dimensions(mapping.array_dimensions)?;
        Ok(mapping)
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

    /// A translator that refuses a UNIQUE constraint that names a column twice,
    /// as PostgreSQL does.
    ///
    /// Only the translator of the statements that a client sends makes this
    /// check. A table that an older version stored can have such a constraint.
    /// The schema load translates that table again, and the load must not fail.
    pub fn with_repeated_unique_column_check(mut self) -> Self {
        self.refuses_repeated_unique_column = true;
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
            self.map_table_name(range_var.relname().unwrap_or_default())
        };
        let name = exact_name(mapped_name);
        let alias = range_var
            .alias()
            .filter(|a| !a.aliasname().unwrap_or_default().is_empty())
            .map(|a| exact_name(a.aliasname().unwrap_or_default()));
        let schema = if range_var.schemaname().unwrap_or_default().is_empty() {
            is_catalog_table_name(name.as_str()).then_some("main")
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

    /// Maps PostgreSQL system table names to their Turso equivalents.
    /// pg_class, pg_namespace, and pg_attribute have virtual table implementations
    /// and are passed through as-is. Other information_schema names are mapped
    /// to SQLite equivalents.
    fn map_table_name(&self, table_name: &str) -> String {
        match table_name {
            // These have virtual table implementations in pg_catalog.rs - pass through
            "pg_class"
            | "pg_namespace"
            | "pg_attribute"
            | "pg_roles"
            | "pg_auth_members"
            | "pg_am"
            | "pg_database"
            | "pg_proc"
            | "pg_policy"
            | "pg_trigger"
            | "pg_index"
            | "pg_constraint"
            | "pg_statistic_ext"
            | "pg_inherits"
            | "pg_rewrite"
            | "pg_foreign_table"
            | "pg_partitioned_table"
            | "pg_type"
            | "pg_collation"
            | "pg_attrdef"
            | "pg_description"
            | "pg_seclabels"
            | "pg_publication"
            | "pg_publication_namespace"
            | "pg_publication_rel"
            | "pg_get_tabledef"
            | "pg_settings"
            | "pg_extension"
            | "pg_tables"
            | "pg_indexes" => table_name.to_string(),
            // Default: keep original name
            _ => table_name.to_string(),
        }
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
        check_row_arguments(
            parse_result
                .statements()
                .filter_map(|statement| statement.stmt())
                .flat_map(NodeRef::descendants),
        )?;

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
            catalog_qualified_calls: self.catalog_qualified_calls.take(),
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
            NodeRef::LockStmt(lock) => self.translate_lock_stub(lock)?,
            NodeRef::DropStmt(drop) => self.translate_drop(drop)?,
            NodeRef::AlterTableStmt(alter) => {
                self.translating_table_definition.set(true);
                let alter_table = self.translate_alter_table(alter);
                self.translating_table_definition.set(false);
                alter_table?
            }
            NodeRef::RenameStmt(rename) => self.translate_rename_stmt(rename)?,
            NodeRef::IndexStmt(idx) => self.translate_create_index(idx)?,
            NodeRef::TruncateStmt(truncate) => self.translate_truncate(truncate)?,
            NodeRef::ViewStmt(_) => self.translate_create_view()?,
            NodeRef::CreateTableAsStmt(ctas) => self.translate_create_table_as(ctas)?,
            NodeRef::CreateEnumStmt(enum_stmt) => self.translate_create_enum(enum_stmt)?,
            NodeRef::AlterEnumStmt(alter) => self.translate_alter_enum(alter)?,
            NodeRef::CreateDomainStmt(domain) => self.translate_create_domain(domain)?,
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
            #[cfg(feature = "test_assign")]
            NodeRef::CreateTrigStmt(trigger) => self.translate_create_trigger(trigger)?,
            _ => {
                let error = ParseError::not_supported(node_ref_name(&node));
                return Err(match unsupported_statement_hint(&node) {
                    Some(hint) => error.with_hint(hint),
                    None => error,
                });
            }
        })
    }

    /// Translates `CREATE TRIGGER name BEFORE INSERT ON table FOR EACH ROW
    /// EXECUTE FUNCTION test_assign('column', 'expression', ...)`, or the same
    /// trigger BEFORE UPDATE or BEFORE UPDATE OF columns. For each
    /// pair of arguments, the trigger sets the column of NEW to the value of the
    /// expression, as the PL/pgSQL function test_assign of the conformance tests
    /// does in PostgreSQL. tursopg has no trigger functions, so this is the only
    /// trigger that it creates, and only in test builds.
    #[cfg(feature = "test_assign")]
    fn translate_create_trigger(
        &self,
        stmt: View<'_, pg_ast::CreateTrigStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        // The bits of a trigger type in PostgreSQL (catalog/pg_trigger.h).
        const TRIGGER_TYPE_BEFORE: i16 = 1 << 1;
        const TRIGGER_TYPE_INSERT: i16 = 1 << 2;
        const TRIGGER_TYPE_UPDATE: i16 = 1 << 4;

        // FIXME(pg-plpgsql): tursopg cannot call a trigger function, so it
        // does what the PL/pgSQL function test_assign does. PostgreSQL gives a
        // trigger function its arguments as text (TG_ARGV). When tursopg runs
        // PL/pgSQL, the tests can define test_assign for tursopg too.
        let function = extract_key_columns(stmt.funcname())?;
        let arguments = extract_key_columns(stmt.args())?;
        if function != [TEST_ASSIGN_FUNCTION]
            || stmt.replace()
            || stmt.isconstraint()
            || !stmt.row()
            || stmt.timing() != TRIGGER_TYPE_BEFORE
            || stmt.when_clause().is_some()
            || !stmt.transition_rels().is_empty()
            || arguments.is_empty()
            || arguments.len() % 2 != 0
        {
            return Err(ParseError::not_supported("CREATE TRIGGER"));
        }
        let event = match stmt.events() {
            TRIGGER_TYPE_INSERT if stmt.columns().is_empty() => ast::TriggerEvent::Insert,
            TRIGGER_TYPE_UPDATE if stmt.columns().is_empty() => ast::TriggerEvent::Update,
            TRIGGER_TYPE_UPDATE => ast::TriggerEvent::UpdateOf(
                extract_key_columns(stmt.columns())?
                    .into_iter()
                    .map(exact_name)
                    .collect(),
            ),
            _ => return Err(ParseError::not_supported("CREATE TRIGGER")),
        };
        let relation = stmt
            .relation()
            .ok_or_else(|| ParseError::internal_error("CREATE TRIGGER missing table name"))?;
        // The PostgreSQL dialect reads each command `SELECT test_assign('column',
        // value)` as an assignment (see postgres/frontend/trigger_body.rs).
        let commands = arguments
            .chunks(2)
            .map(|pair| {
                let column = format!("'{}'", pair[0].replace('\'', "''"));
                let call = ast::Expr::FunctionCall {
                    name: exact_name(TEST_ASSIGN_FUNCTION),
                    distinctness: None,
                    args: vec![
                        Box::new(ast::Expr::Literal(ast::Literal::String(column))),
                        Box::new(self.translate_test_assign_value(&pair[1])?),
                    ],
                    order_by: vec![],
                    within_group: vec![],
                    filter_over: ast::FunctionTail {
                        filter_clause: None,
                        over_clause: None,
                    },
                    schema_expr: Default::default(),
                };
                Ok(ast::TriggerCmd::Select(ast::Select {
                    with: None,
                    body: ast::SelectBody {
                        select: ast::OneSelect::Select {
                            distinctness: None,
                            columns: vec![ast::ResultColumn::Expr(Box::new(call), None)],
                            from: None,
                            where_clause: None,
                            group_by: None,
                            window_clause: vec![],
                        },
                        compounds: vec![],
                    },
                    order_by: vec![],
                    limit: None,
                }))
            })
            .collect::<Result<Vec<_>, ParseError>>()?;
        Ok(ast::Stmt::CreateTrigger {
            temporary: false,
            if_not_exists: false,
            trigger_name: ast::QualifiedName::single(exact_name(
                stmt.trigname().unwrap_or_default(),
            )),
            time: Some(ast::TriggerTime::Before),
            event,
            tbl_name: self.qualified_name_from_range_var(relation)?,
            for_each_row: true,
            when_clause: None,
            commands,
        })
    }

    /// The value that a test_assign trigger gives a column, from the text of
    /// its expression. As in the PL/pgSQL function, the expression reads the
    /// row as `new`.
    #[cfg(feature = "test_assign")]
    fn translate_test_assign_value(&self, expression: &str) -> Result<ast::Expr, ParseError> {
        let not_one_value =
            || ParseError::not_supported(format!("the test_assign value \"{expression}\""));
        let parsed = crate::parse(&format!("SELECT {expression}"))?;
        let statements: Vec<_> = parsed.statements().collect();
        let [statement] = statements.as_slice() else {
            return Err(not_one_value());
        };
        let Some(NodeRef::SelectStmt(select)) = statement.stmt() else {
            return Err(not_one_value());
        };
        // The PL/pgSQL function puts the text in `SELECT <text> AS v FROM ...`,
        // so PostgreSQL refuses a text with a clause, such as `1 WHERE false`.
        let stored = select
            .ast()
            .try_get::<pg_ast::SelectStmt>(select.id().node());
        let only_targets = stored.map(|stored| pg_ast::SelectStmt {
            target_list: stored.target_list,
            limit_option: stored.limit_option,
            op: stored.op,
            ..Default::default()
        });
        if stored != only_targets.as_ref() {
            return Err(not_one_value());
        }
        let targets: Vec<_> = select.target_list().iter().collect();
        let [Some(NodeRef::ResTarget(target))] = targets.as_slice() else {
            return Err(not_one_value());
        };
        if target.val().is_none() {
            return Err(not_one_value());
        }
        self.translate_expr(target.val())
    }

    fn translate_explain(&self, explain: View<'_, ExplainStmt>) -> Result<ast::Cmd, ParseError> {
        if !explain.options().is_empty() {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "EXPLAIN options are not supported".to_string(),
            ));
        }
        let query = explain
            .query()
            .ok_or_else(|| ParseError::internal_error("EXPLAIN missing statement".to_string()))?;
        Ok(ast::Cmd::ExplainQueryPlan {
            stmt: self.translate_node(query)?,
            format: ast::EqpFormat::Text,
        })
    }

    fn translate_lock_stub(&self, lock: View<'_, LockStmt>) -> Result<ast::Stmt, ParseError> {
        if lock.mode() != 1 || lock.nowait() {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "only LOCK IN ACCESS SHARE MODE without NOWAIT is supported".to_string(),
            ));
        }
        Ok(ast::Stmt::Select(ast::Select {
            with: None,
            body: ast::SelectBody {
                select: ast::OneSelect::Select {
                    distinctness: None,
                    columns: vec![ast::ResultColumn::Expr(
                        Box::new(ast::Expr::Literal(ast::Literal::Numeric("0".into()))),
                        None,
                    )],
                    from: None,
                    where_clause: None,
                    group_by: None,
                    window_clause: vec![],
                },
                compounds: vec![],
            },
            order_by: vec![],
            limit: Some(ast::Limit {
                expr: Box::new(ast::Expr::FunctionCall {
                    name: exact_name("pg_lock_access_share"),
                    distinctness: None,
                    args: vec![],
                    order_by: vec![],
                    within_group: vec![],
                    filter_over: ast::FunctionTail {
                        filter_clause: None,
                        over_clause: None,
                    },
                    schema_expr: Default::default(),
                }),
                offset: None,
            }),
        }))
    }

    /// Translate a PostgreSQL CREATE TABLE statement into Turso AST.
    /// PG-created tables are always STRICT to enable Turso custom types.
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

        let mut check_names = std::collections::HashSet::new();
        for elt in create.table_elts() {
            match elt {
                Some(NodeRef::Constraint(c)) => {
                    if !c.conname().unwrap_or_default().is_empty() {
                        check_names.insert(c.conname().unwrap_or_default().to_string());
                    }
                }
                Some(NodeRef::ColumnDef(col)) => {
                    for constraint in col.constraints().iter().flatten() {
                        if let NodeRef::Constraint(c) = constraint {
                            if !c.conname().unwrap_or_default().is_empty() {
                                check_names.insert(c.conname().unwrap_or_default().to_string());
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Check for table-level PK (to suppress column-level PK emission)
        let mut has_table_pk = false;
        for elt in create.table_elts() {
            let Some(ref inner) = elt else { continue };
            if let NodeRef::Constraint(constraint) = inner {
                let contype = constraint.contype();
                if contype == ConstrType::ConstrPrimary {
                    has_table_pk = true;
                    break;
                }
            }
        }

        validate_generated_columns(
            create.table_elts(),
            relation,
            create.inh_relations().is_empty(),
            &[],
            self.is_scalar_function.as_deref(),
        )?;

        reject_restrict_reference_after_table_foreign_key_action(create.table_elts())?;
        for elt in create.table_elts() {
            let Some(ref inner) = elt else { continue };
            match inner {
                NodeRef::ColumnDef(col_def) => {
                    let (col, foreign_key) = self.translate_create_table_column(
                        *col_def,
                        has_table_pk,
                        relation,
                        &tbl_name,
                        &mut serial_sequences,
                        &mut check_names,
                    )?;
                    columns.push(col);
                    // PostgreSQL applies the foreign keys of a table in the
                    // order in which it creates them, which is the order of
                    // the text. Turso, as SQLite, puts the keys of REFERENCES
                    // clauses before the FOREIGN KEY table constraints. As a
                    // table constraint, the key keeps its place in the text.
                    if let Some(fk) = foreign_key {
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
                                constraint: self
                                    .unique_constraint(&extract_key_columns(constraint.keys())?)?,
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
                                &mut check_names,
                            ));
                            table_constraints.push(self.pg_fk_to_table_constraint(&fk, &columns));
                        }
                        ConstrType::ConstrCheck => {
                            if let Some(ref raw_expr) = constraint.raw_expr() {
                                let expr = self.translate_expr(Some(*raw_expr))?;
                                table_constraints.push(ast::NamedTableConstraint {
                                    name: Some(exact_name(self.new_table_constraint_name(
                                        relation,
                                        *constraint,
                                        check_constraint_column(*constraint),
                                        "check",
                                        &mut check_names,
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

        merge_unique_with_primary_key(&mut columns, &mut table_constraints);
        let stmt = ast::Stmt::CreateTable {
            temporary: false,
            if_not_exists: create.if_not_exists(),
            tbl_name,
            body: ast::CreateTableBody::ColumnsAndConstraints {
                columns,
                constraints: table_constraints,
                options: ast::TableOptions {
                    without_rowid_text: None,
                    strict_text: Some("STRICT".to_string()),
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
        self.translating_table_definition.set(true);
        let create_table = self.translate_create_table(create);
        self.translating_table_definition.set(false);
        let (stmt, serial_sequences) = create_table?;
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
            catalog_qualified_calls: self.catalog_qualified_calls.take(),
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
        has_table_pk: bool,
        relation: View<'_, RangeVar>,
        tbl_name: &ast::QualifiedName,
        serial_sequences: &mut Vec<SerialSequence>,
        check_names: &mut std::collections::HashSet<String>,
    ) -> Result<(ast::ColumnDefinition, Option<PgForeignKey>), ParseError> {
        use pg_ast::ConstrType;

        reject_column_def_clauses(col_def)?;
        let name = col_def.colname().unwrap_or_default().to_string();
        let pg_type = self.column_type_name(col_def)?;
        let typmods = extract_integer_typmods(col_def)?;

        let is_serial = is_serial_type(&pg_type);

        let mapping = self.map_column_type(&pg_type, &typmods)?;

        // Serial does NOT imply PRIMARY KEY in PostgreSQL
        let mut is_primary_key = false;
        let mut pk_conname: Option<ast::Name> = None;
        let mut is_not_null = col_def.is_not_null() || is_serial;
        let mut is_unique = false;
        let mut unique_conname: Option<ast::Name> = None;
        let mut default_expr: Option<ast::Expr> = None;
        let mut foreign_key: Option<PgForeignKey> = None;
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
                ConstrType::ConstrNotnull => is_not_null = true,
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
                    explicit_default = true;
                    default_expr = Some(self.translate_expr(Some(raw_expr))?);
                }
                ConstrType::ConstrCheck => {
                    if let Some(ref raw_expr) = constraint.raw_expr() {
                        check_constraints.push(ast::NamedColumnConstraint {
                            name: Some(exact_name(self.new_table_constraint_name(
                                relation,
                                constraint,
                                check_constraint_column(constraint),
                                "check",
                                check_names,
                            ))),
                            constraint: ast::ColumnConstraint::Check {
                                expr: Box::new(self.translate_expr(Some(*raw_expr))?),
                                source: None,
                            },
                        });
                    }
                }
                ConstrType::ConstrForeign => {
                    if foreign_key.is_some() {
                        return Err(ParseError::not_supported(
                            "multiple REFERENCES on one column",
                        ).with_hint("Declare each foreign key as a separate table constraint: FOREIGN KEY (col) REFERENCES table."));
                    }
                    let mut fk = extract_foreign_key(constraint)?;
                    fk.name = Some(self.new_table_constraint_name(
                        relation,
                        constraint,
                        Some(name.clone()),
                        "fkey",
                        check_names,
                    ));
                    foreign_key = Some(fk);
                }
                ConstrType::ConstrGenerated => {
                    stored_generated_constraint =
                        Some(self.translate_generated_constraint(constraint, tbl_name)?);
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
                    let Some(identity_type) = SequenceDataType::of_name(&pg_type) else {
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
                    ));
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
        if has_identity && explicit_null {
            return Err(ParseError::syntax_error(format!(
                "conflicting NULL/NOT NULL declarations for column \"{name}\" of table \"{}\"",
                tbl_name.name.as_str()
            )));
        }

        // Build the type with size parameters (e.g. varchar(4), numeric(10,2))
        let col_type = if mapping.type_name.is_empty() {
            None
        } else {
            let size = match mapping.type_params.as_slice() {
                [p, s] => Some(ast::TypeSize::TypeSize(
                    Box::new(ast::Expr::Literal(ast::Literal::Numeric(p.to_string()))),
                    Box::new(ast::Expr::Literal(ast::Literal::Numeric(s.to_string()))),
                )),
                [n] => Some(ast::TypeSize::MaxSize(Box::new(ast::Expr::Literal(
                    ast::Literal::Numeric(n.to_string()),
                )))),
                _ => None,
            };
            Some(ast::Type {
                namespace: None,
                name: mapping.type_name.clone(),
                size,
                array_dimensions: mapping.array_dimensions,
            })
        };

        // Build constraints list
        let mut constraints = Vec::new();

        // For serial columns, add DEFAULT nextval('namespace.tablename_colname_seq')
        if is_serial && default_expr.is_none() {
            default_expr = Some(
                self.serial_default(
                    tbl_name,
                    &name,
                    None,
                    SequenceOptions::new(
                        [],
                        Some(
                            SequenceDataType::of_name(&mapping.type_name)
                                .expect("a serial column has an integer type"),
                        ),
                    )?,
                    serial_sequences,
                ),
            );
        }

        // PRIMARY KEY (only on column level if there's no table-level PK)
        if is_primary_key && !has_table_pk {
            constraints.push(ast::NamedColumnConstraint {
                name: pk_conname,
                constraint: ast::ColumnConstraint::PrimaryKey {
                    order: None,
                    conflict_clause: None,
                    auto_increment: false,
                },
            });
        }

        // NOT NULL (don't duplicate if already PK)
        if is_not_null && !is_primary_key {
            constraints.push(ast::NamedColumnConstraint {
                name: None,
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
                col_type,
                constraints,
            },
            foreign_key,
        ))
    }

    /// The name of the sequence of serial column `column` of table
    /// `tbl_name`, and whether it is `<table>_<column>_seq`. It is, unless a
    /// relation of the table's schema has that name; then it is the first
    /// of `<table>_<column>_seq1`, `<table>_<column>_seq2`, ... that none
    /// has, as PostgreSQL names it.
    fn serial_sequence_name(&self, tbl_name: &ast::QualifiedName, column: &str) -> (String, bool) {
        let name = default_serial_sequence_name(tbl_name, column);
        let Some(is_taken) = &self.relation_name_is_taken else {
            return (name, true);
        };
        let schema = serial_sequence_namespace(tbl_name);
        if !is_taken(&schema, &name) {
            return (name, true);
        }
        let free_name = (1..)
            .map(|n| format!("{name}{n}"))
            .find(|name| !is_taken(&schema, name))
            .expect("the numbers never run out");
        (free_name, false)
    }

    /// Record the sequence of a serial or identity column and return the
    /// `nextval` default that draws from it.
    fn serial_default(
        &self,
        tbl_name: &ast::QualifiedName,
        column: &str,
        explicit_name: Option<String>,
        options: SequenceOptions,
        serial_sequences: &mut Vec<SerialSequence>,
    ) -> ast::Expr {
        let (seq_name, has_default_name) = match explicit_name {
            Some(name) => {
                let is_default = name == default_serial_sequence_name(tbl_name, column);
                (name, is_default)
            }
            None => self.serial_sequence_name(tbl_name, column),
        };
        // The stored text of a table of a schema names the table by its
        // mangled name, and the sequence's mangled name is that name with
        // the same suffix, so the default names the sequence that way.
        let sequence = if bare_table_name(tbl_name.name.as_str()) != tbl_name.name.as_str() {
            vec![seq_name.clone()]
        } else {
            vec![serial_sequence_namespace(tbl_name), seq_name.clone()]
        };
        let sequence: Vec<&str> = sequence.iter().map(String::as_str).collect();
        serial_sequences.push(SerialSequence {
            column: column.to_string(),
            schema: serial_sequence_namespace(tbl_name),
            name: seq_name,
            has_default_name,
            options,
        });
        ast::Expr::FunctionCall {
            name: exact_name("nextval"),
            distinctness: None,
            args: vec![Box::new(ast::Expr::Literal(ast::Literal::String(format!(
                "'{}'",
                crate::sequence_name_text(&sequence).replace('\'', "''")
            ))))],
            order_by: vec![],
            within_group: vec![],
            filter_over: ast::FunctionTail {
                filter_clause: None,
                over_clause: None,
            },
            schema_expr: Default::default(),
        }
    }

    /// Translate `GENERATED ALWAYS AS (expr) STORED` of a column of table `tbl_name`.
    fn translate_generated_constraint(
        &self,
        constraint: View<'_, Constraint>,
        tbl_name: &ast::QualifiedName,
    ) -> Result<ast::NamedColumnConstraint, ParseError> {
        let raw_expr = constraint
            .raw_expr()
            .ok_or_else(|| ParseError::internal_error("GENERATED column missing expression"))?;
        if constraint.generated_kind() == b'v' {
            return Err(ParseError::not_supported("a virtual generated column")
                .with_hint("Use GENERATED ALWAYS AS (...) STORED."));
        }
        self.generation_expression_table
            .replace(Some(bare_table_name(tbl_name.name.as_str()).to_string()));
        let expr = self.translate_expr(Some(raw_expr));
        self.generation_expression_table.replace(None);
        Ok(ast::NamedColumnConstraint {
            name: None,
            constraint: ast::ColumnConstraint::Generated {
                generated_always: true,
                expr: Box::new(expr?),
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
        let using_expr = policy
            .qual()
            .map(|expr| self.translate_expr(Some(expr)).map(Box::new))
            .transpose()?;
        let check_expr = policy
            .with_check()
            .map(|expr| self.translate_expr(Some(expr)).map(Box::new))
            .transpose()?;
        let using_sql = policy
            .qual()
            .map(|condition| written_condition(table, true, condition))
            .transpose()?;
        let check_sql = policy
            .with_check()
            .map(|condition| written_condition(table, false, condition))
            .transpose()?;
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
                validate_generated_columns(
                    cmd.def().map(Some),
                    relation,
                    false,
                    &self.existing_generated_columns,
                    self.is_scalar_function.as_deref(),
                )?;
                let col = self.translate_column_def(col_def, &name)?;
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
                self.translate_column_def(col_def, &name)?;
                return Err(ParseError::not_supported(
                    "ALTER TABLE ... ALTER COLUMN ... TYPE",
                ));
            }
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
                    self.unique_constraint(&columns)?,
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
                    expr: Box::new(self.translate_expr(Some(raw_expr))?),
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
    fn new_table_constraint_name(
        &self,
        relation: View<'_, RangeVar>,
        constraint: View<'_, Constraint>,
        columns: Option<String>,
        label: &str,
        used_names: &mut std::collections::HashSet<String>,
    ) -> String {
        if !constraint.conname().unwrap_or_default().is_empty() {
            return constraint.conname().unwrap_or_default().to_string();
        }
        let name = self.default_constraint_name(relation, columns.as_deref(), label, |name, _| {
            !used_names.insert(name.to_string())
        });
        self.chosen_constraint_names
            .borrow_mut()
            .push((constraint.location() as usize, name.clone()));
        name
    }

    /// The engine's UNIQUE table constraint on `columns`. With
    /// `with_repeated_unique_column_check`, a column that `columns` names twice
    /// is an error, as in PostgreSQL.
    fn unique_constraint(&self, columns: &[String]) -> Result<ast::TableConstraint, ParseError> {
        if self.refuses_repeated_unique_column {
            for (position, column) in columns.iter().enumerate() {
                if columns[..position].iter().any(|earlier| earlier == column) {
                    return Err(ParseError::sqlstate(
                        ERRCODE_DUPLICATE_COLUMN,
                        format!("column \"{column}\" appears twice in unique constraint"),
                    ));
                }
            }
        }
        Ok(ast::TableConstraint::Unique {
            columns: columns
                .iter()
                .map(|column| ast::SortedColumn {
                    expr: Box::new(ast::Expr::Id(exact_name(column.as_str()))),
                    order: None,
                    nulls: None,
                })
                .collect(),
            conflict_clause: None,
        })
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
        tbl_name: &ast::QualifiedName,
    ) -> Result<ast::ColumnDefinition, ParseError> {
        use pg_ast::ConstrType;

        let col_name = exact_name(col_def.colname().unwrap_or_default());
        reject_column_def_clauses(col_def)?;

        let pg_type = self.column_type_name(col_def)?;
        if is_serial_type(&pg_type) {
            let integer_type = match pg_type.to_uppercase().as_str() {
                "SERIAL2" | "SMALLSERIAL" => "smallint",
                "SERIAL8" | "BIGSERIAL" => "bigint",
                _ => "integer",
            };
            return Err(
                ParseError::not_supported(format!("{pg_type} in ALTER TABLE")).with_hint(format!(
                    "Create a sequence, add the column as {integer_type} NOT NULL DEFAULT nextval('seq'), then run ALTER SEQUENCE ... OWNED BY."
                )),
            );
        }
        let typmods = extract_integer_typmods(col_def)?;
        let mapping = self.map_column_type(&pg_type, &typmods)?;
        let size = match mapping.type_params.as_slice() {
            [p, s] => Some(ast::TypeSize::TypeSize(
                Box::new(ast::Expr::Literal(ast::Literal::Numeric(p.to_string()))),
                Box::new(ast::Expr::Literal(ast::Literal::Numeric(s.to_string()))),
            )),
            [n] => Some(ast::TypeSize::MaxSize(Box::new(ast::Expr::Literal(
                ast::Literal::Numeric(n.to_string()),
            )))),
            _ => None,
        };
        let col_type = Some(ast::Type {
            namespace: None,
            name: mapping.type_name,
            size,
            array_dimensions: mapping.array_dimensions,
        });

        let mut constraints = Vec::new();
        for constraint_node in col_def.constraints() {
            let Some(NodeRef::Constraint(constraint)) = constraint_node else {
                return Err(ParseError::internal_error(
                    "unexpected column constraint node",
                ));
            };
            reject_constraint_attributes(constraint)?;
            let contype = constraint.contype();
            let constraint_ast = match contype {
                ConstrType::ConstrNotnull => Some(ast::ColumnConstraint::NotNull {
                    nullable: false,
                    conflict_clause: None,
                }),
                ConstrType::ConstrDefault => {
                    let raw_expr = constraint
                        .raw_expr()
                        .ok_or_else(|| ParseError::internal_error("DEFAULT missing expression"))?;
                    Some(ast::ColumnConstraint::Default(Box::new(
                        self.translate_expr(Some(raw_expr))?,
                    )))
                }
                ConstrType::ConstrGenerated => Some(
                    self.translate_generated_constraint(constraint, tbl_name)?
                        .constraint,
                ),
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

        Ok(ast::ColumnDefinition {
            col_name,
            col_type,
            constraints,
        })
    }

    fn translate_create_index(&self, idx: View<'_, IndexStmt>) -> Result<ast::Stmt, ParseError> {
        let relation = idx
            .relation()
            .ok_or_else(|| ParseError::internal_error("CREATE INDEX missing table name"))?;
        let tbl_name = exact_name(self.map_table_name(relation.relname().unwrap_or_default()));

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

        self.translating_index.set(true);
        let index_parts = self.translate_index_parts(idx);
        self.translating_index.set(false);
        let (columns, where_clause) = index_parts?;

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
                Box::new(ast::Expr::Id(exact_name(elem.name().unwrap_or_default())))
            } else if let Some(ref expr_node) = elem.expr() {
                Box::new(self.translate_expr(Some(*expr_node))?)
            } else {
                return Err(ParseError::internal_error(
                    "CREATE INDEX: index element has no name or expression",
                ));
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
            Some(Box::new(self.translate_expr(Some(wc))?))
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
            Some(NodeRef::String(s)) => {
                ast::QualifiedName::single(exact_name(s.sval().to_string()))
            }
            // PostgreSQL never drops the element type here: DROP TYPE on
            // `t[]` fails because `t` requires its array type, and DROP DOMAIN
            // on it fails because an array type is not a domain. Turso has no
            // array types for user-defined types to report these errors on.
            Some(NodeRef::TypeName(tn)) if !tn.array_bounds().is_empty() => {
                return Err(ParseError::not_supported(format!(
                    "DROP {} on an array type",
                    drop_object_type_name(remove_type)
                )));
            }
            // PostgreSQL looks the type up first and then refuses the modifier
            // with 42601, so a missing type still gets 42704, or is skipped
            // with IF EXISTS. The parser cannot tell if the type exists.
            Some(NodeRef::TypeName(tn)) if !tn.typmods().is_empty() => {
                return Err(ParseError::not_supported(format!(
                    "DROP {} with a type modifier",
                    drop_object_type_name(remove_type)
                )));
            }
            Some(NodeRef::TypeName(tn)) => {
                ast::QualifiedName::single(exact_name(match remove_type {
                    ObjectType::ObjectType | ObjectType::ObjectDomain => self.type_target_name(
                        tn.names(),
                        usize::try_from(tn.location()).ok(),
                        TypeResolution::Dropped,
                    )?,
                    _ => object_name(tn.names(), is_default_schema, "type")?,
                }))
            }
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
            ObjectType::ObjectType => Ok(ast::Stmt::DropType {
                if_exists: drop.missing_ok(),
                type_name: qualified_name.name.as_str().to_string(),
            }),
            ObjectType::ObjectDomain => Ok(ast::Stmt::DropDomain {
                if_exists: drop.missing_ok(),
                domain_name: qualified_name.name.as_str().to_string(),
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

    /// Translate CREATE MATERIALIZED VIEW and CREATE TABLE AS (both parsed
    /// by PG as CreateTableAsStmt, distinguished by objtype).
    fn translate_create_table_as(
        &self,
        ctas: View<'_, CreateTableAsStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        use pg_ast::ObjectType;

        let objtype = ctas.objtype();

        let label = match objtype {
            ObjectType::ObjectMatview => "CREATE MATERIALIZED VIEW",
            ObjectType::ObjectTable => "CREATE TABLE AS",
            _ => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "CREATE TABLE AS: unsupported object type",
                ));
            }
        };

        let into_clause = ctas
            .into()
            .ok_or_else(|| ParseError::internal_error(format!("{label}: missing INTO clause")))?;

        let query_node = ctas
            .query()
            .ok_or_else(|| ParseError::internal_error(format!("{label}: missing query")))?;
        let select_stmt = match Some(query_node) {
            Some(NodeRef::SelectStmt(s)) => s,
            _ => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("{label}: expected SELECT statement"),
                ));
            }
        };

        if objtype == ObjectType::ObjectTable {
            return self.translate_ctas_table(into_clause, select_stmt, ctas.if_not_exists());
        }

        let relation = into_clause.rel().ok_or_else(|| {
            ParseError::internal_error("CREATE MATERIALIZED VIEW: missing view name")
        })?;
        let view_name = self.qualified_name_from_range_var(relation)?;
        reject_into_clause(into_clause, relation, "CREATE MATERIALIZED VIEW")?;
        if into_clause.skip_data() {
            return Err(ParseError::not_supported(
                "CREATE MATERIALIZED VIEW ... WITH NO DATA",
            ));
        }

        // Column aliases from the INTO clause
        let columns: Vec<ast::IndexedColumn> = into_clause
            .col_names()
            .iter()
            .filter_map(|node| match node {
                Some(NodeRef::String(s)) => Some(ast::IndexedColumn {
                    col_name: exact_name(s.sval()),
                    collation_name: None,
                    order: None,
                }),
                _ => None,
            })
            .collect();

        let select = self.translate_select(select_stmt)?;

        Ok(ast::Stmt::CreateMaterializedView {
            if_not_exists: ctas.if_not_exists(),
            view_name,
            columns,
            select,
        })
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
                returning: self.translate_returning(insert.returning_clause(), relation, true)?,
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
        } else {
            // INSERT ... SELECT
            let select = self.translate_select(select_stmt)?;
            (ast::InsertBody::Select(select, upsert), columns)
        };

        let returning = self.translate_returning(insert.returning_clause(), relation, true)?;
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
                        .map(|(_, item)| Ok(Box::new(self.translate_expr(item)?)))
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
                        Some(val),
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
            Some(Box::new(self.translate_expr(Some(where_node))?))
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
        let returning = self.translate_returning(
            update.returning_clause(),
            relation,
            update.from_clause().is_empty(),
        )?;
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
            Some(Box::new(self.translate_expr(Some(where_node))?))
        } else {
            None
        };

        let returning = self.translate_returning(delete.returning_clause(), relation, true)?;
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
        let with_function_in_from = self.call_set_returning_function_in_from(select)?;
        let select = match &with_function_in_from {
            Some(tree) => built(tree, select.id())?,
            None => select,
        };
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
            Some(self.translate_expr(Some(where_clause))?)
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
            let mut leaves = Vec::new();
            if matches!(
                leftmost.op(),
                pg_ast::SetOperation::SetopUnion | pg_ast::SetOperation::SetopIntersect
            ) && same_operator_leaves(rarg, leftmost.op(), leftmost.all(), &mut leaves)
            {
                for leaf in leaves.into_iter().rev() {
                    right_operands.push((operator, leaf));
                }
            } else {
                right_operands.push((operator, rarg));
            }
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
            refuse_untyped_values_column(select)?;
            return Ok(ast::OneSelect::Values(
                self.translate_values(select.values_lists(), false)?.0,
            ));
        }

        let with_function_in_from = self.call_set_returning_function_in_from(select)?;
        let select = match &with_function_in_from {
            Some(tree) => built(tree, select.id())?,
            None => select,
        };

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
            Some(self.translate_expr(Some(where_clause))?)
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

    /// A copy of the tree of `select` in which `select` has the
    /// set-returning function of its select list called in FROM: `SELECT
    /// f(a) FROM t` is `SELECT s.s AS f FROM t, LATERAL f(a) AS s(s)`, where
    /// `s` is `SELECT_LIST_FUNCTION`. None when the select list calls no
    /// set-returning function.
    ///
    /// FIXME(pg-project-set): PostgreSQL computes the rows of a set-returning
    /// function of a select list in a step of its own (ProjectSet), after
    /// GROUP BY, the aggregates, the window functions and DISTINCT ON, and
    /// reads two functions in step. The call in FROM computes the rows before
    /// all of them, so the statement is moved only when nothing runs between
    /// WHERE and that step, and is refused otherwise. Such a step in the
    /// plan of the engine replaces this.
    fn call_set_returning_function_in_from(
        &self,
        select: View<'_, SelectStmt>,
    ) -> Result<Option<pg_ast::Ast>, ParseError> {
        let mut calls = Vec::new();
        for (position, target) in select.target_list().iter().enumerate() {
            let Some(NodeRef::ResTarget(target)) = target else {
                continue;
            };
            let Some(NodeRef::FuncCall(call)) = target.val() else {
                continue;
            };
            let name = function_name(call.funcname())?;
            if let Some(function) = self.set_returning_function(&name, call.args().len())? {
                calls.push((position, target, call, function));
            }
        }
        let Some((position, target, call, function)) = calls.pop() else {
            return Ok(None);
        };
        let name = function.proname;
        let unsupported = |what: &str| {
            ParseError::not_supported(format!(
                "the set-returning function {name} in a select list {what}"
            ))
            .with_hint("Call the function in FROM.")
        };
        if !calls.is_empty() {
            return Err(unsupported("with another set-returning function"));
        }
        if function_column_names(function).len() != 1 {
            return Err(unsupported("when it returns more than one column"));
        }
        let is_distinct_on = select.distinct_clause().iter().any(|key| key.is_some());
        let has_an_earlier_step = !select.group_clause().is_empty()
            || select.having_clause().is_some()
            || !select.window_clause().is_empty()
            || is_distinct_on
            || has_aggregate_outside_subqueries(select.target_list())
            || has_aggregate_outside_subqueries(select.sort_clause());
        if has_an_earlier_step {
            return Err(unsupported(
                "with GROUP BY, HAVING, DISTINCT ON, an aggregate or a window function",
            ));
        }
        if select.target_list().iter().any(is_bare_star) {
            return Err(unsupported("with *"));
        }
        // The statement is changed in a copy of its tree.
        let mut tree = select.ast().clone();
        let aliasname = tree
            .strs_mut()
            .push(SELECT_LIST_FUNCTION)
            .map_err(|_| ParseError::internal_error("no room for a string in the tree"))?;
        let colnames = alloc_names(&mut tree, &[SELECT_LIST_FUNCTION])?;
        let alias = tree.alloc(pg_ast::Alias {
            aliasname: Some(aliasname),
            colnames,
        });
        let items = tree.lists_mut().list_make(&[Some(call.id().node())]);
        let function_list = tree.alloc(pg_ast::List { items });
        let functions = tree.lists_mut().list_make(&[Some(function_list.node())]);
        let range_function = tree.alloc(pg_ast::RangeFunction {
            lateral: true,
            functions,
            alias: Some(alias),
            ..Default::default()
        });
        let fields = alloc_names(&mut tree, &[SELECT_LIST_FUNCTION, SELECT_LIST_FUNCTION])?;
        let column_ref = tree.alloc(pg_ast::ColumnRef {
            fields,
            location: pg_ast::Loc::UNKNOWN,
        });
        let mut column = stored(&tree, target.id())?;
        if target.name().unwrap_or_default().is_empty() {
            column.name = Some(
                tree.strs_mut()
                    .push(name)
                    .map_err(|_| ParseError::internal_error("no room for a string in the tree"))?,
            );
        }
        column.val = Some(column_ref.node());
        let column = tree.alloc(column);
        let mut statement = stored(&tree, select.id())?;
        let from_clause = tree
            .lists_mut()
            .list_copy(statement.from_clause)
            .map_err(list_too_long)?;
        statement.from_clause = tree
            .lists_mut()
            .lappend(from_clause, Some(range_function.node()))
            .map_err(list_too_long)?;
        let mut targets = tree.lists().items(statement.target_list).to_vec();
        if let Some(item) = targets.get_mut(position) {
            *item = Some(column.node());
        }
        statement.target_list = tree.lists_mut().new_list(&targets).map_err(list_too_long)?;
        *tree.get_mut(select.id()) = statement;
        Ok(Some(tree))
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
        // A COLLATE that names the binary collation is translated to nothing, so two
        // expressions that PostgreSQL finds different would compare as the same.
        if distinct_clause.iter().all(|node| node.is_none()) {
            let has_order_by = !select.sort_clause().is_empty();
            if has_order_by
                && Self::has_collate(select.target_list().iter().chain(select.sort_clause()))
            {
                return Err(ParseError::not_supported(
                    "COLLATE in a SELECT DISTINCT with ORDER BY",
                ));
            }
            return Ok(Some(ast::SelectDistinctness::Distinct));
        }
        if Self::has_collate(distinct_clause.iter().chain(select.sort_clause())) {
            return Err(ParseError::not_supported(
                "COLLATE in a SELECT DISTINCT ON expression or in its ORDER BY",
            ));
        }
        Self::reject_constant_that_is_not_a_position(distinct_clause, "DISTINCT ON")?;
        let exprs = distinct_clause
            .iter()
            .map(|node| self.translate_expr(node).map(Box::new))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(ast::SelectDistinctness::DistinctOn(exprs)))
    }

    fn has_collate<'a>(exprs: impl IntoIterator<Item = Option<NodeRef<'a>>>) -> bool {
        exprs
            .into_iter()
            .flatten()
            .flat_map(NodeRef::descendants)
            .any(|node| matches!(node, NodeRef::CollateClause(_)))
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
                other => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        format!("Unsupported FROM item type: {other:?}"),
                    ));
                }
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
            _ => Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                format!("Unsupported FROM clause type: {from_item:?}"),
            )),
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
        })
    }

    fn translate_range_function(
        &self,
        range_func: View<'_, RangeFunction>,
    ) -> Result<ast::SelectTable, ParseError> {
        // RangeFunction.functions is a list of function-call items.
        // Each item is a List node whose first element is the FuncCall.
        if range_func.functions().len() > 1 {
            return Err(ParseError::not_supported(
                "ROWS FROM with several functions",
            ).with_hint("Call each function WITH ORDINALITY, FULL JOIN them on the ordinality columns, and ORDER BY the ordinality to keep the row order."));
        }
        let func_item = range_func
            .functions()
            .first()
            .ok_or_else(|| ParseError::internal_error("RangeFunction has no functions"))?;

        let (func_call, rows_from_column_definitions) = match func_item {
            Some(NodeRef::List(list)) => {
                let Some(NodeRef::FuncCall(func_call)) = list.items().first().flatten() else {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        "RangeFunction list item is not a FuncCall",
                    ));
                };
                let column_definitions = match list.items().get(1).flatten() {
                    None => ListRef::new(range_func.ast(), pg_ast::ListId::NIL),
                    Some(NodeRef::List(definitions)) => definitions.items(),
                    Some(_) => {
                        return Err(ParseError::internal_error(
                            "invalid column definition list inside ROWS FROM",
                        ));
                    }
                };
                (func_call, column_definitions)
            }
            Some(NodeRef::FuncCall(func_call)) => (
                func_call,
                ListRef::new(range_func.ast(), pg_ast::ListId::NIL),
            ),
            _ => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("Unsupported RangeFunction item: {func_item:?}"),
                ));
            }
        };
        let after_alias = range_func.coldeflist();
        let column_definitions = match (rows_from_column_definitions, after_alias) {
            (in_rows_from, after_alias) if after_alias.is_empty() => in_rows_from,
            (in_rows_from, after_alias) if in_rows_from.is_empty() => after_alias,
            _ => {
                return Err(ParseError::not_supported(
                    "a column definition list both inside and after ROWS FROM",
                ));
            }
        };

        // A function that a user defines returns one value, so none can be
        // in the FROM clause, and the functions of tursopg are in no schema.
        object_name(func_call.funcname(), is_pg_catalog, "function")?;
        let func_name = function_name(func_call.funcname())?;
        self.note_catalog_qualified_call(func_call);
        let func_name = func_name.as_str();
        if func_call.func_variadic()
            || func_call.agg_star()
            || func_call.agg_distinct()
            || func_call.agg_filter().is_some()
            || !func_call.agg_order().is_empty()
            || func_call.agg_within_group()
            || func_call.over().is_some()
        {
            return Err(ParseError::not_supported(
                "VARIADIC, *, DISTINCT, ORDER BY, FILTER or OVER on a function in FROM",
            ));
        }

        let returns_record = matches!(
            func_name,
            "json_to_record" | "json_to_recordset" | "jsonb_to_record" | "jsonb_to_recordset"
        );
        if !returns_record
            && rewritten_function(func_name).is_none()
            && !column_definitions.is_empty()
        {
            return Err(ParseError::not_supported(format!(
                "a column definition list on {func_name}()"
            )));
        }

        if let Some(function) = self.set_returning_function(func_name, func_call.args().len())? {
            return self.translate_set_returning_function(function, range_func, func_call);
        }

        // Translate arguments
        let args: Vec<Box<ast::Expr>> = func_call
            .args()
            .iter()
            .map(|arg| Ok(Box::new(self.translate_expr(arg)?)))
            .collect::<Result<Vec<_>, ParseError>>()?;

        let alias = range_func
            .alias()
            .map(|a| ast::As::Elided(exact_name(a.aliasname().unwrap_or_default().to_string())));

        // PostgreSQL exposes scalar functions in FROM position as one-row,
        // one-column tables (clients issue `SELECT * FROM current_schema()`),
        // but core's TableCall path resolves only table-valued functions, so
        // desugar these zero-argument session functions into a subselect.
        // The TEXT cast keeps the wire column text-typed; a bare subselect
        // column comes back as bytea.
        if args.is_empty() && matches!(func_name, "current_schema" | "current_database" | "version")
        {
            let result_name = range_func.alias().map_or(func_name, |range_alias| {
                range_alias.aliasname().unwrap_or_default()
            });
            let names = range_function_column_names(range_func, vec![result_name.to_string()])?;
            let call = ast::Expr::FunctionCall {
                name: exact_name(func_name),
                distinctness: None,
                args: vec![],
                order_by: vec![],
                within_group: vec![],
                filter_over: ast::FunctionTail {
                    filter_clause: None,
                    over_clause: None,
                },
                schema_expr: Default::default(),
            };
            let cast = ast::Expr::Cast {
                expr: Box::new(call),
                type_name: Some(ast::Type {
                    namespace: None,
                    name: "TEXT".to_string(),
                    size: None,
                    array_dimensions: 0,
                }),
            };
            let select = ast::Select {
                with: None,
                body: ast::SelectBody {
                    select: ast::OneSelect::Select {
                        distinctness: None,
                        columns: [
                            cast,
                            bigint(ast::Expr::Literal(ast::Literal::Numeric("1".into()))),
                        ]
                        .into_iter()
                        .zip(names)
                        .map(|(expr, name)| {
                            ast::ResultColumn::Expr(
                                Box::new(expr),
                                Some(ast::As::Elided(exact_name(name))),
                            )
                        })
                        .collect(),
                        from: None,
                        where_clause: None,
                        group_by: None,
                        window_clause: vec![],
                    },
                    compounds: vec![],
                },
                order_by: vec![],
                limit: None,
            };
            return Ok(ast::SelectTable::Select {
                select,
                alias,
                lateral: false,
            });
        }

        if let Some(function) = rewritten_function(func_name) {
            return translate_rewritten_function(
                function,
                range_func,
                args,
                CallSyntax {
                    arg_count: func_call.args().len(),
                    schema_qualified: func_call.funcname().len() > 1,
                    has_column_definition_list: !column_definitions.is_empty(),
                },
            );
        }
        if returns_record {
            return self.translate_json_to_record(
                func_name,
                range_func,
                column_definitions,
                &args,
                alias,
            );
        }
        if range_func.ordinality() {
            return Err(ParseError::not_supported(format!(
                "WITH ORDINALITY on {func_name}()"
            )));
        }
        if !POSTGRES_TABLE_FUNCTIONS.contains(&func_name) && !func_name.starts_with("pragma_") {
            let error = ParseError::not_supported(format!("{func_name} as a function in FROM"));
            return Err(
                if self
                    .is_scalar_function
                    .as_ref()
                    .is_some_and(|is_scalar| is_scalar(func_name))
                {
                    error.with_hint(format!(
                        "Call the function in the select list: SELECT {func_name}(...)."
                    ))
                } else {
                    error
                },
            );
        }
        reject_column_aliases(range_func.alias(), "a function")?;

        Ok(ast::SelectTable::TableCall(
            function_qualified_name(func_name),
            args,
            alias,
            None,
        ))
    }

    /// The row of `pg_proc` of the set-returning function `name` that
    /// tursopg runs and that takes `arg_count` arguments. None when tursopg
    /// runs no set-returning function of that name and number of arguments:
    /// a user can define a function with the name and another number.
    fn set_returning_function(
        &self,
        name: &str,
        arg_count: usize,
    ) -> Result<Option<&'static turso_pg_catalog::PgProc>, ParseError> {
        let rows: Vec<_> = set_returning_functions(name)
            .iter()
            .filter(|row| table_function(row.prosrc).is_some())
            .collect();
        if rows.is_empty() {
            return Ok(None);
        }
        // FIXME(pg-catalog): PostgreSQL chooses the row by the types of the
        // arguments (func_get_detail), and fills in the default values of
        // pg_proc.proargdefaults and the VARIADIC array. Only the number of
        // arguments is known here. Function resolution on an expression
        // tree that carries PostgreSQL types replaces this.
        let unsupported = || ParseError::not_supported(format!("this call of {name} in FROM"));
        if rows
            .iter()
            .any(|row| row.pronargdefaults != 0 || row.provariadic != 0)
        {
            return Err(unsupported());
        }
        let mut with_this_count = rows
            .iter()
            .filter(|row| usize::try_from(row.pronargs) == Ok(arg_count));
        match (with_this_count.next(), with_this_count.next()) {
            (Some(row), None) => Ok(Some(row)),
            (Some(_), Some(_)) => Err(unsupported()),
            (None, _) => Ok(None),
        }
    }

    fn translate_set_returning_function(
        &self,
        function: &turso_pg_catalog::PgProc,
        range_func: View<'_, RangeFunction>,
        func_call: View<'_, FuncCall>,
    ) -> Result<ast::SelectTable, ParseError> {
        let args = func_call
            .args()
            .iter()
            .zip(function.proargtypes)
            .map(|(arg, arg_type)| Ok(Box::new(self.translate_argument(arg, *arg_type)?)))
            .collect::<Result<Vec<_>, ParseError>>()?;
        let table = table_function(function.prosrc)
            .expect("tursopg runs each set-returning function that the translator chooses");
        let mut names = function_column_names(function);
        let sources = table
            .columns
            .iter()
            .map(|column| ast::Expr::Id(exact_name(*column)))
            .collect();
        let has_named_result = function.proargnames.is_some();
        if let ([name], Some(table_alias), false) =
            (names.as_mut_slice(), range_func.alias(), has_named_result)
        {
            table_alias.aliasname().unwrap_or_default().clone_into(name);
        }
        lateral_function_call(
            range_func,
            function.proname,
            ast::QualifiedName::fullname(exact_name("main"), exact_name(table.module)),
            args,
            sources,
            names,
        )
    }

    /// The argument `arg` of a function, cast to the type `arg_type` that the
    /// row of `pg_proc` declares for it.
    fn translate_argument(
        &self,
        arg: Option<NodeRef<'_>>,
        arg_type: turso_pg_catalog::Oid,
    ) -> Result<ast::Expr, ParseError> {
        let declared = turso_pg_catalog::PG_TYPE
            .iter()
            .find(|row| row.oid == arg_type)
            .expect("pg_type has the type of each argument of a function");
        if declared.typtype == 'p' {
            return self.translate_expr(arg);
        }
        // FIXME(pg-catalog): The cast is an explicit cast, so an argument
        // whose type has only an explicit cast to the declared type is
        // accepted. PostgreSQL's can_coerce_type accepts an argument only
        // when its type is the declared type or has an implicit cast to it
        // (pg_cast.castcontext 'i'), and fails with 42883 otherwise. An
        // expression tree that carries PostgreSQL types replaces this.
        let arg =
            arg.ok_or_else(|| ParseError::internal_error("TypeCast missing inner expression"))?;
        let mut tree = pg_ast::Ast::new("");
        let names = alloc_names(&mut tree, &["pg_catalog", declared.typname])?;
        let type_name = tree.alloc(pg_ast::TypeName {
            names,
            typemod: -1,
            location: pg_ast::Loc::UNKNOWN,
            ..Default::default()
        });
        self.translate_cast(arg, Some(built(&tree, type_name)?))
    }

    fn translate_json_to_record(
        &self,
        func_name: &str,
        range_func: View<'_, RangeFunction>,
        column_definitions: ListRef<'_>,
        args: &[Box<ast::Expr>],
        alias: Option<ast::As>,
    ) -> Result<ast::SelectTable, ParseError> {
        if range_func.ordinality() && !range_func.coldeflist().is_empty() {
            return Err(ParseError::sqlstate(
                ERRCODE_SYNTAX_ERROR,
                "WITH ORDINALITY cannot be used with a column definition list",
            ));
        }
        let [arg] = args else {
            return Err(ParseError::sqlstate(
                ERRCODE_UNDEFINED_FUNCTION,
                format!("{func_name} requires exactly one argument"),
            ));
        };
        if column_definitions.is_empty() {
            return Err(ParseError::syntax_error(
                "a column definition list is required for functions returning \"record\"",
            ));
        }
        let column_definitions = column_definitions
            .iter()
            .map(|node| match node {
                Some(NodeRef::ColumnDef(definition)) => Ok(definition),
                _ => Err(ParseError::internal_error("invalid column definition list")),
            })
            .collect::<Result<Vec<_>, ParseError>>()?;
        if column_definitions.iter().any(|definition| {
            definition
                .type_name()
                .is_some_and(|t| !t.typmods().is_empty())
        }) {
            return Err(ParseError::not_supported(
                "a type modifier in a column definition list",
            ));
        }
        let names = range_function_column_names(
            range_func,
            column_definitions
                .iter()
                .map(|definition| definition.colname().unwrap_or_default().to_string())
                .collect(),
        )?;
        let is_recordset = func_name.ends_with("recordset");
        let (arg_type, other_type_errors, scalar_error) = match func_name {
            "json_to_recordset" => (
                "array",
                vec![("object", format!("cannot call {func_name} on an object"))],
                format!("cannot call {func_name} on a scalar"),
            ),
            "jsonb_to_recordset" => (
                "array",
                vec![],
                format!("cannot call {func_name} on a non-array"),
            ),
            _ => (
                "object",
                vec![("array", "cannot call populate_composite on an array".into())],
                "cannot call populate_composite on a scalar".into(),
            ),
        };
        let checked_arg = json_type_or_raise(
            json_type(vec![arg.clone()]),
            (**arg).clone(),
            arg_type,
            &other_type_errors,
            &scalar_error,
        );
        let arg_subquery = ast::SelectTable::Select {
            select: ast::Select {
                with: None,
                body: ast::SelectBody {
                    select: ast::OneSelect::Select {
                        distinctness: None,
                        columns: vec![ast::ResultColumn::Expr(
                            Box::new(checked_arg),
                            Some(ast::As::Elided(exact_name("json"))),
                        )],
                        from: None,
                        where_clause: None,
                        group_by: None,
                        window_clause: vec![],
                    },
                    compounds: vec![],
                },
                order_by: vec![],
                limit: None,
            },
            alias: Some(ast::As::Elided(exact_name("arg"))),
            lateral: false,
        };
        let arg_json = ast::Expr::Qualified(exact_name("arg"), exact_name("json"));
        let (source, joins) = if is_recordset {
            let json_each = ast::SelectTable::TableCall(
                ast::QualifiedName::single(exact_name("json_each")),
                vec![Box::new(arg_json)],
                Some(ast::As::Elided(exact_name("element"))),
                None,
            );
            let element =
                |column: &str| ast::Expr::Qualified(exact_name("element"), exact_name(column));
            (
                json_type_or_raise(
                    element("type"),
                    element("value"),
                    "object",
                    &[],
                    &format!("argument of {func_name} must be an array of objects"),
                ),
                vec![ast::JoinedSelectTable {
                    operator: ast::JoinOperator::Comma,
                    table: Box::new(json_each),
                    constraint: None,
                }],
            )
        } else {
            (arg_json, vec![])
        };
        let mut columns = column_definitions
            .iter()
            .zip(&names)
            .map(|(col_def, name)| {
                let type_name = col_def.type_name().ok_or_else(|| {
                    ParseError::internal_error(format!(
                        "column {} missing type",
                        col_def.colname().unwrap_or_default()
                    ))
                })?;
                let written = self.read_type_name(type_name)?;
                let is_json = written.dimensions() == 0
                    && matches!(written.base().to_lowercase().as_str(), "json" | "jsonb");
                let cast_type = Some(cast_target_type(&written)?);
                // jsonb_field() finds the field as -> does: of two fields with
                // the same name, the last one counts, as in PostgreSQL. A JSON
                // path of SQLite finds the first one. SQLite's operators then
                // read the value of the field for the cast to the column type.
                let field = Box::new(function_call(
                    "jsonb_field",
                    vec![
                        source.clone(),
                        ast::Expr::Literal(ast::Literal::String(format!(
                            "'{}'",
                            col_def.colname().unwrap_or_default().replace('\'', "''")
                        ))),
                    ],
                ));
                let root = Box::new(ast::Expr::Literal(ast::Literal::String("'$'".into())));
                let extract = |operator| ast::Expr::Binary(field.clone(), operator, root.clone());
                let reads_json_text = is_json
                    || cast_type.as_ref().is_some_and(|t| {
                        ["text", "varchar", "bpchar"]
                            .iter()
                            .any(|name| t.name.eq_ignore_ascii_case(name))
                    });
                let value = if reads_json_text {
                    let mut when_then_pairs = vec![(
                        Box::new(ast::Expr::Literal(ast::Literal::String("'null'".into()))),
                        Box::new(ast::Expr::Literal(ast::Literal::Null)),
                    )];
                    if !is_json {
                        when_then_pairs.push((
                            Box::new(ast::Expr::Literal(ast::Literal::String("'text'".into()))),
                            Box::new(extract(ast::Operator::ArrowRightShift)),
                        ));
                    }
                    ast::Expr::Case {
                        base: Some(Box::new(json_type(vec![field.clone()]))),
                        when_then_pairs,
                        else_expr: Some(Box::new(extract(ast::Operator::ArrowRight))),
                    }
                } else {
                    // The column type reads the field from its text, as in
                    // PostgreSQL: 1.5 is not an integer.
                    ast::Expr::Cast {
                        expr: Box::new(extract(ast::Operator::ArrowRightShift)),
                        type_name: Some(ast::Type {
                            namespace: None,
                            name: "text".to_string(),
                            size: None,
                            array_dimensions: 0,
                        }),
                    }
                };
                let cast = ast::Expr::Cast {
                    expr: Box::new(value),
                    type_name: cast_type,
                };
                Ok(ast::ResultColumn::Expr(
                    Box::new(cast),
                    Some(ast::As::Elided(exact_name(name.clone()))),
                ))
            })
            .collect::<Result<Vec<_>, ParseError>>()?;
        if range_func.ordinality() {
            let name = names.last().expect("WITH ORDINALITY adds a column name");
            columns.push(ast::ResultColumn::Expr(
                Box::new(row_number()),
                Some(ast::As::Elided(exact_name(name.clone()))),
            ));
        }
        Ok(ast::SelectTable::Select {
            select: ast::Select {
                with: None,
                body: ast::SelectBody {
                    select: ast::OneSelect::Select {
                        distinctness: None,
                        columns,
                        from: Some(ast::FromClause {
                            select: Box::new(arg_subquery),
                            joins,
                        }),
                        where_clause: None,
                        group_by: None,
                        window_clause: vec![],
                    },
                    compounds: vec![],
                },
                order_by: vec![],
                limit: None,
            },
            alias: Some(alias.unwrap_or_else(|| ast::As::Elided(exact_name(func_name)))),
            lateral: true,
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
                _ => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        format!("Unsupported left side of JOIN: {larg:?}"),
                    ));
                }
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
                _ => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        format!("Unsupported right side of JOIN: {rarg:?}"),
                    ));
                }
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
            other => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("Unsupported join type: {other:?}"),
                ))
            }
        };
        if join_expr.is_natural() {
            jt |= ast::JoinType::NATURAL;
        }
        let operator = ast::JoinOperator::TypedJoin(if jt.is_empty() { None } else { Some(jt) });

        // Translate join constraint (ON / USING)
        let constraint = if let Some(quals) = join_expr.quals() {
            Some(ast::JoinConstraint::On(Box::new(
                self.translate_expr(Some(quals))?,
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
                            let expr = self.translate_expr(Some(val))?;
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
                            let expr = self.translate_expr(Some(val))?;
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

    fn translate_expr(&self, node: Option<NodeRef<'_>>) -> Result<ast::Expr, ParseError> {
        match node {
            Some(NodeRef::ColumnRef(col_ref)) => self.translate_column_ref(col_ref),
            Some(NodeRef::AConst(a_const)) => self.translate_const(a_const),
            Some(NodeRef::AExpr(a_expr)) => self.translate_a_expr(a_expr),
            Some(NodeRef::BoolExpr(bool_expr)) => self.translate_bool_expr(bool_expr),
            Some(NodeRef::FuncCall(func_call)) => self.translate_func_call(func_call),
            Some(NodeRef::CaseExpr(case_expr)) => self.translate_case_expr(case_expr),
            Some(NodeRef::CollateClause(collate)) => self.translate_collate_clause(collate),
            Some(NodeRef::TypeCast(type_cast)) => self.translate_type_cast(type_cast),
            Some(NodeRef::SubLink(sub_link)) => self.translate_sublink(sub_link),
            Some(NodeRef::RowExpr(row)) => self.translate_row_expr(row),
            Some(NodeRef::NullTest(null_test)) => self.translate_null_test(null_test),
            Some(NodeRef::ParamRef(param_ref)) => self.translate_param_ref(param_ref),
            Some(NodeRef::BooleanTest(bt)) => self.translate_boolean_test(bt),
            Some(NodeRef::CoalesceExpr(coalesce)) => self.translate_coalesce(coalesce),
            Some(NodeRef::MinMaxExpr(minmax)) => self.translate_min_max(minmax),
            Some(NodeRef::SqlvalueFunction(svf)) => self.translate_sql_value_function(svf),
            Some(NodeRef::SetToDefault(_)) => {
                // DEFAULT in a VALUES row — core's resolve_defaults_in_row()
                // replaces Expr::Default with the column's schema default.
                Ok(ast::Expr::Default)
            }
            Some(NodeRef::AArrayExpr(array_expr)) => self.translate_array_expr(array_expr),
            Some(NodeRef::AIndirection(indirection)) => self.translate_indirection(indirection),
            Some(NodeRef::NamedArgExpr(_)) => Err(ParseError::not_supported(
                "a named argument in a function call",
            )),
            Some(NodeRef::AStar(_)) => {
                // SELECT * - this should be handled as ResultColumn::Star in translate_target_list
                Err(ParseError::internal_error(
                    "AStar should not be translated as expression".to_string(),
                ))
            }
            _ => Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                format!("Unsupported expression type: {node:?}"),
            )),
        }
    }

    /// Translates a column reference.
    #[inline(never)]
    fn translate_column_ref(&self, col_ref: View<'_, ColumnRef>) -> Result<ast::Expr, ParseError> {
        // Extract column name from fields
        if let Some(field) = col_ref.fields().first() {
            match field {
                Some(NodeRef::String(s)) => {
                    if col_ref.fields().len() == 1 {
                        // Simple column reference
                        Ok(ast::Expr::Id(exact_name(s.sval().to_string())))
                    } else {
                        // Qualified column reference (table.column)
                        let mut parts = vec![];
                        for field in col_ref.fields() {
                            let Some(NodeRef::String(s)) = field else {
                                return Err(ParseError::not_supported(
                                    "table.* inside an expression",
                                ));
                            };
                            parts.push(s.sval().to_string());
                        }
                        match parts.len() {
                            3 if self.generation_expression_table.borrow().as_deref()
                                == Some(parts[1].as_str()) =>
                            {
                                Ok(ast::Expr::Id(exact_name(parts[2].clone())))
                            }
                            3 => {
                                // schema.table.column. The table name is not mapped:
                                // FROM aliases a renamed table with its original name.
                                Ok(ast::Expr::DoublyQualified(
                                    exact_name(schema_qualifier(&parts[0])?),
                                    exact_name(parts[1].clone()),
                                    exact_name(parts[2].clone()),
                                ))
                            }
                            2 if self.generation_expression_table.borrow().as_deref()
                                == Some(parts[0].as_str()) =>
                            {
                                Ok(ast::Expr::Id(exact_name(parts[1].clone())))
                            }
                            2 => {
                                // table.column
                                Ok(ast::Expr::Qualified(
                                    exact_name(parts[0].clone()),
                                    exact_name(parts[1].clone()),
                                ))
                            }
                            _ => Err(ParseError::not_supported("a cross-database reference")),
                        }
                    }
                }
                Some(NodeRef::AStar(_)) => {
                    // SELECT * case - should be handled in translate_target_list, not here
                    Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        "AStar should be handled in target list, not as expression".to_string(),
                    ))
                }
                other => Err(ParseError::internal_error(format!(
                    "Invalid column reference, expected String or AStar but got: {other:?}"
                ))),
            }
        } else {
            Err(ParseError::internal_error(
                "Empty column reference".to_string(),
            ))
        }
    }

    /// Translates a COLLATE clause.
    #[inline(never)]
    fn translate_collate_clause(
        &self,
        collate: View<'_, CollateClause>,
    ) -> Result<ast::Expr, ParseError> {
        if !is_binary_collation(collate.collname()) {
            return Err(ParseError::not_supported(
                "a non-binary COLLATE in an expression",
            ));
        }
        let arg = collate.arg().ok_or_else(|| {
            ParseError::internal_error("COLLATE clause missing inner expression".to_string())
        })?;
        let arg = self.translate_expr(Some(arg))?;
        if is_default_collation(collate.collname()) {
            return Ok(arg);
        }
        // The catalogs print COLLATE BINARY as COLLATE "C".
        Ok(ast::Expr::Collate(
            Box::new(arg),
            ast::Name::from_string("BINARY"),
        ))
    }

    /// Translates a type cast.
    #[inline(never)]
    fn translate_type_cast(&self, type_cast: View<'_, TypeCast>) -> Result<ast::Expr, ParseError> {
        let arg = type_cast
            .arg()
            .ok_or_else(|| ParseError::internal_error("TypeCast missing inner expression"))?;
        self.translate_cast(arg, type_cast.type_name())
    }

    /// The cast of `arg` to `pg_type_name`, as `arg::pg_type_name` is
    /// translated. `arg` and the type name can be in different trees.
    fn translate_cast(
        &self,
        arg: NodeRef<'_>,
        pg_type_name: Option<View<'_, TypeName>>,
    ) -> Result<ast::Expr, ParseError> {
        let mut expr = Box::new(self.translate_expr(Some(arg))?);
        let pg_type_name =
            pg_type_name.ok_or_else(|| ParseError::internal_error("TypeCast missing type name"))?;
        let written = self.read_type_name_as(
            pg_type_name,
            TypeResolution::CastTarget {
                dimensions: pg_type_name.array_bounds().len(),
            },
        );
        let written = match written {
            Err(ParseError::Sqlstate {
                sqlstate: ERRCODE_FEATURE_NOT_SUPPORTED,
                ..
            }) => written,
            Err(error) => return Err(error),
            Ok(_) => written,
        };
        if !pg_type_name.typmods().is_empty() && !written.as_ref().is_ok_and(takes_modifier_in_cast)
        {
            let error = ParseError::not_supported("a type modifier in a cast");
            let written = written.ok().map(|written| written.sql_name());
            let hint = match written.as_deref().map(str::to_ascii_lowercase).as_deref() {
                Some("varchar") => Some("Use substr(x, 1, n)."),
                _ => None,
            };
            let error = match hint {
                Some(hint) => error.with_hint(hint),
                None => error,
            };
            return Err(error);
        }
        let written = written?;
        if written.sql_name().eq_ignore_ascii_case("int8") {
            expr = Box::new(int8_cast_operand(Some(arg), *expr));
        }
        let mut type_name = cast_target_type(&written)?;
        let modifiers = type_name_integer_typmods(pg_type_name)?;
        let params = map_pg_type(&written.sql_name(), &modifiers)
            .map(|mapping| mapping.type_params)
            .unwrap_or_default();
        type_name.size = type_size_of_modifiers(&params);
        Ok(ast::Expr::Cast {
            expr,
            type_name: Some(type_name),
        })
    }

    /// Translates a ROW constructor.
    #[inline(never)]
    fn translate_row_expr(&self, row: View<'_, RowExpr>) -> Result<ast::Expr, ParseError> {
        // The engine reads a one-element row value as a parenthesized scalar,
        // so ROW(1) = 1 would be true where PostgreSQL rejects it.
        if row.args().len() < 2 {
            return Err(ParseError::not_supported(
                "a ROW constructor with fewer than two values",
            ));
        }
        self.translate_row(row)
    }

    /// Translates an IS [NOT] NULL test.
    #[inline(never)]
    fn translate_null_test(&self, null_test: View<'_, NullTest>) -> Result<ast::Expr, ParseError> {
        use pg_ast::NullTestType;
        let arg = null_test
            .arg()
            .ok_or_else(|| ParseError::internal_error("NullTest missing arg".to_string()))?;
        let null_test_of = |expr: ast::Expr| match null_test.nulltesttype() {
            NullTestType::IsNotNull => ast::Expr::NotNull(Box::new(expr)),
            _ => ast::Expr::IsNull(Box::new(expr)),
        };
        if !matches!(arg, NodeRef::RowExpr(_)) {
            return Ok(null_test_of(self.translate_operand(Some(arg))?));
        }
        // A row IS NULL when every value in it is null, and IS NOT NULL
        // when every value in it is not null.
        let ast::Expr::Parenthesized(values) = self.translate_expr(Some(arg))? else {
            unreachable!("a ROW constructor translates to a row value");
        };
        Ok(values
            .into_iter()
            .map(|value| null_test_of(ast::Expr::Parenthesized(vec![value])))
            .reduce(|result, test| {
                ast::Expr::Binary(Box::new(result), ast::Operator::And, Box::new(test))
            })
            .expect("a ROW constructor has at least two values"))
    }

    /// Translates a parameter reference such as $1.
    #[inline(never)]
    fn translate_param_ref(&self, param_ref: View<'_, ParamRef>) -> Result<ast::Expr, ParseError> {
        // $1, $2, etc. — translate to Parameter("$N")
        let index = std::num::NonZeroU32::new(param_ref.number() as u32).ok_or_else(|| {
            ParseError::sqlstate(
                ERRCODE_UNDEFINED_PARAMETER,
                format!("there is no parameter ${}", param_ref.number()),
            )
        })?;

        let declared = self.parameter_types.get(param_ref.number() as usize - 1);
        Ok(ast::Expr::Parameter(match declared {
            Some(ty) => ast::Parameter::declared(index, ty.clone()),
            None => ast::Parameter::indexed(index),
        }))
    }

    /// Translates an IS [NOT] TRUE, FALSE or UNKNOWN test.
    #[inline(never)]
    fn translate_boolean_test(&self, bt: View<'_, BooleanTest>) -> Result<ast::Expr, ParseError> {
        use pg_ast::BoolTestType;
        let arg = bt
            .arg()
            .ok_or_else(|| ParseError::internal_error("BooleanTest missing arg"))?;
        let expr = self.translate_operand(Some(arg))?;
        // Map IS TRUE / IS FALSE / IS NOT TRUE / IS NOT FALSE / IS UNKNOWN / IS NOT UNKNOWN
        match bt.booltesttype() {
            BoolTestType::IsTrue => Ok(ast::Expr::Binary(
                Box::new(expr),
                ast::Operator::Is,
                Box::new(ast::Expr::Literal(ast::Literal::True)),
            )),
            BoolTestType::IsNotTrue => Ok(ast::Expr::Binary(
                Box::new(expr),
                ast::Operator::IsNot,
                Box::new(ast::Expr::Literal(ast::Literal::True)),
            )),
            BoolTestType::IsFalse => Ok(ast::Expr::Binary(
                Box::new(expr),
                ast::Operator::Is,
                Box::new(ast::Expr::Literal(ast::Literal::False)),
            )),
            BoolTestType::IsNotFalse => Ok(ast::Expr::Binary(
                Box::new(expr),
                ast::Operator::IsNot,
                Box::new(ast::Expr::Literal(ast::Literal::False)),
            )),
            BoolTestType::IsUnknown => Ok(ast::Expr::IsNull(Box::new(expr))),
            BoolTestType::IsNotUnknown => Ok(ast::Expr::NotNull(Box::new(expr))),
        }
    }

    /// Translates a COALESCE expression.
    #[inline(never)]
    fn translate_coalesce(
        &self,
        coalesce: View<'_, CoalesceExpr>,
    ) -> Result<ast::Expr, ParseError> {
        let args = coalesce
            .args()
            .iter()
            .map(|a| Ok(Box::new(self.translate_expr(a)?)))
            .collect::<Result<Vec<_>, ParseError>>()?;
        Ok(ast::Expr::FunctionCall {
            name: exact_name("COALESCE"),
            distinctness: None,
            args,
            order_by: vec![],
            within_group: vec![],
            filter_over: ast::FunctionTail {
                filter_clause: None,
                over_clause: None,
            },
            schema_expr: Default::default(),
        })
    }

    /// Translates a GREATEST or LEAST expression.
    #[inline(never)]
    fn translate_min_max(&self, minmax: View<'_, MinMaxExpr>) -> Result<ast::Expr, ParseError> {
        use pg_ast::MinMaxOp;
        let func_name = match minmax.op() {
            MinMaxOp::IsGreatest => crate::functions::GREATEST_FUNCTION,
            MinMaxOp::IsLeast => crate::functions::LEAST_FUNCTION,
        };
        let args = minmax
            .args()
            .iter()
            .map(|a| Ok(Box::new(self.translate_expr(a)?)))
            .collect::<Result<Vec<_>, ParseError>>()?;
        Ok(ast::Expr::FunctionCall {
            name: exact_name(func_name),
            distinctness: None,
            args,
            order_by: vec![],
            within_group: vec![],
            filter_over: ast::FunctionTail {
                filter_clause: None,
                over_clause: None,
            },
            schema_expr: Default::default(),
        })
    }

    /// Translates a function that SQL names without parentheses, such as CURRENT_DATE.
    #[inline(never)]
    fn translate_sql_value_function(
        &self,
        svf: View<'_, SqlValueFunction>,
    ) -> Result<ast::Expr, ParseError> {
        use pg_ast::SqlValueFunctionOp;
        if matches!(
            svf.op(),
            SqlValueFunctionOp::SvfopCurrentTimeN
                | SqlValueFunctionOp::SvfopCurrentTimestampN
                | SqlValueFunctionOp::SvfopLocaltimeN
                | SqlValueFunctionOp::SvfopLocaltimestampN
        ) {
            // pg_query gives the N variants only when a precision was
            // written. PostgreSQL rounds to it; tursopg cannot yet.
            let error = ParseError::not_supported(
                "a fractional-second precision on CURRENT_TIME/CURRENT_TIMESTAMP/LOCALTIME/LOCALTIMESTAMP",
            );
            return Err(
                if svf.op() == SqlValueFunctionOp::SvfopCurrentTimestampN && svf.typmod() == 0 {
                    error.with_hint("Use date_trunc('second', CURRENT_TIMESTAMP + interval '500 milliseconds').")
                } else {
                    error
                },
            );
        }
        // CURRENT_TIME returns a timetz, which tursopg refuses.
        match svf.op() {
            // CURRENT_DATE is the date of now(), the time the
            // transaction started, in the session time zone (UTC).
            SqlValueFunctionOp::SvfopCurrentDate => Ok(ast::Expr::Cast {
                expr: Box::new(function_call("now", vec![])),
                type_name: Some(ast::Type {
                    namespace: None,
                    name: "date".to_string(),
                    size: None,
                    array_dimensions: 0,
                }),
            }),
            SqlValueFunctionOp::SvfopCurrentTime | SqlValueFunctionOp::SvfopCurrentTimeN => {
                check_type_is_supported("timetz", 0)?;
                Ok(ast::Expr::Literal(ast::Literal::CurrentTime))
            }
            SqlValueFunctionOp::SvfopLocaltime | SqlValueFunctionOp::SvfopLocaltimeN => {
                Ok(ast::Expr::Cast {
                    expr: Box::new(function_call("now", vec![])),
                    type_name: Some(ast::Type {
                        namespace: None,
                        name: "time".to_string(),
                        size: None,
                        array_dimensions: 0,
                    }),
                })
            }
            // CURRENT_TIMESTAMP is now(), the time the transaction
            // started, and LOCALTIMESTAMP is that time as a timestamp
            // in the session's time zone, which is always UTC.
            SqlValueFunctionOp::SvfopCurrentTimestamp
            | SqlValueFunctionOp::SvfopCurrentTimestampN => Ok(function_call("now", vec![])),

            SqlValueFunctionOp::SvfopLocaltimestamp | SqlValueFunctionOp::SvfopLocaltimestampN => {
                Ok(ast::Expr::Cast {
                    expr: Box::new(function_call("now", vec![])),
                    type_name: Some(ast::Type {
                        namespace: None,
                        name: "timestamp".to_string(),
                        size: None,
                        array_dimensions: 0,
                    }),
                })
            }
            SqlValueFunctionOp::SvfopCurrentUser => Ok(RoleKeyword::CurrentUser.literal()),
            SqlValueFunctionOp::SvfopCurrentRole => Ok(RoleKeyword::CurrentRole.literal()),
            SqlValueFunctionOp::SvfopUser => Ok(RoleKeyword::User.literal()),
            SqlValueFunctionOp::SvfopSessionUser => Ok(RoleKeyword::SessionUser.literal()),
            // The bare keywords route through the frontend scalars so both
            // syntaxes share one implementation and agree with pg_catalog.
            SqlValueFunctionOp::SvfopCurrentSchema => Ok(ast::Expr::FunctionCall {
                name: exact_name("current_schema"),
                distinctness: None,
                args: vec![],
                order_by: vec![],
                within_group: vec![],
                filter_over: ast::FunctionTail {
                    filter_clause: None,
                    over_clause: None,
                },
                schema_expr: Default::default(),
            }),
            SqlValueFunctionOp::SvfopCurrentCatalog => Ok(ast::Expr::FunctionCall {
                name: exact_name("current_database"),
                distinctness: None,
                args: vec![],
                order_by: vec![],
                within_group: vec![],
                filter_over: ast::FunctionTail {
                    filter_clause: None,
                    over_clause: None,
                },
                schema_expr: Default::default(),
            }),
        }
    }

    /// Translates an ARRAY[...] constructor.
    #[inline(never)]
    fn translate_array_expr(
        &self,
        array_expr: View<'_, AArrayExpr>,
    ) -> Result<ast::Expr, ParseError> {
        // Desugar ARRAY[...] into array(...) function call
        let args = array_expr
            .elements()
            .iter()
            .map(|e| Ok(Box::new(self.translate_expr(e)?)))
            .collect::<Result<Vec<_>, ParseError>>()?;
        Ok(ast::Expr::FunctionCall {
            name: exact_name("array"),
            distinctness: None,
            args,
            order_by: vec![],
            within_group: vec![],
            filter_over: ast::FunctionTail {
                filter_clause: None,
                over_clause: None,
            },
            schema_expr: Default::default(),
        })
    }

    /// Translates a subscript or field selection.
    #[inline(never)]
    fn translate_indirection(
        &self,
        indirection: View<'_, AIndirection>,
    ) -> Result<ast::Expr, ParseError> {
        let arg = indirection
            .arg()
            .ok_or_else(|| ParseError::internal_error("AIndirection missing arg"))?;
        let mut expr = self.translate_expr(Some(arg))?;
        if matches!(arg, NodeRef::AIndirection(_)) {
            expr = ast::Expr::Parenthesized(vec![Box::new(expr)]);
        }
        check_array_subscripts(indirection.indirection())?;
        let mut after_slice = false;
        let any_slice = indirection.indirection().iter().any(|step| {
            matches!(
                step,
                Some(NodeRef::AIndices(indices)) if indices.is_slice()
            )
        });
        // Each indirection step is either an index (AIndices) or a field name (String)
        for step in indirection.indirection() {
            match step {
                Some(NodeRef::AIndices(indices)) => {
                    if indices.is_slice() || any_slice {
                        let (start, end) =
                            match (indices.is_slice(), indices.lidx(), indices.uidx()) {
                                (true, Some(start), Some(end)) => (Some(start), end),
                                (true, None, _) => {
                                    return Err(ParseError::sqlstate(
                                        ERRCODE_FEATURE_NOT_SUPPORTED,
                                        "Array slice missing lower index",
                                    ))
                                }
                                (true, _, None) | (false, _, None) => {
                                    return Err(ParseError::sqlstate(
                                        ERRCODE_FEATURE_NOT_SUPPORTED,
                                        "Array slice missing upper index",
                                    ))
                                }
                                (false, _, Some(index)) => (None, index),
                            };
                        let start_expr = match start {
                            Some(start) => self.translate_expr(Some(start))?,
                            None => ast::Expr::Literal(ast::Literal::Numeric("1".to_string())),
                        };
                        let end_expr = self.translate_expr(Some(end))?;
                        if let (true, ast::Expr::FunctionCall { args, .. }) =
                            (after_slice, &mut expr)
                        {
                            args.push(Box::new(start_expr));
                            args.push(Box::new(end_expr));
                            continue;
                        }
                        after_slice = true;
                        expr = ast::Expr::FunctionCall {
                            name: exact_name("array_slice"),
                            distinctness: None,
                            args: vec![Box::new(expr), Box::new(start_expr), Box::new(end_expr)],
                            order_by: vec![],
                            within_group: vec![],
                            filter_over: ast::FunctionTail {
                                filter_clause: None,
                                over_clause: None,
                            },
                            schema_expr: Default::default(),
                        };
                    } else {
                        after_slice = false;
                        // Subscript: expr[index] → array_element(expr, index)
                        let index_node = indices.uidx().ok_or_else(|| {
                            ParseError::internal_error("Array subscript missing index")
                        })?;
                        let index_expr = self.translate_expr(Some(index_node))?;
                        expr = ast::Expr::FunctionCall {
                            name: exact_name("array_element"),
                            distinctness: None,
                            args: vec![Box::new(expr), Box::new(index_expr)],
                            order_by: vec![],
                            within_group: vec![],
                            filter_over: ast::FunctionTail {
                                filter_clause: None,
                                over_clause: None,
                            },
                            schema_expr: Default::default(),
                        };
                    }
                }
                Some(NodeRef::String(s)) => {
                    // Field access: expr.field — treat as qualified name
                    expr = ast::Expr::Qualified(
                        match expr {
                            ast::Expr::Id(name) => name,
                            _ => {
                                return Err(ParseError::sqlstate(
                                    ERRCODE_FEATURE_NOT_SUPPORTED,
                                    "Field access on non-identifier expression",
                                ))
                            }
                        },
                        exact_name(s.sval().to_string()),
                    );
                }
                other => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        format!("Unsupported indirection step: {other:?}"),
                    ));
                }
            }
        }
        Ok(expr)
    }

    fn translate_const(&self, a_const: View<'_, AConst>) -> Result<ast::Expr, ParseError> {
        if a_const.isnull() {
            return Ok(ast::Expr::Literal(ast::Literal::Null));
        }
        if let Some(val) = a_const.val() {
            match val {
                Val::Ival(i) => Ok(ast::Expr::Literal(ast::Literal::Numeric(i.to_string()))),
                Val::Sval(s) => {
                    // Turso's AST expects string literals to include surrounding single quotes
                    // (sanitize_string strips them during bytecode emission)
                    let quoted = format!("'{}'", s.replace('\'', "''"));
                    Ok(ast::Expr::Literal(ast::Literal::String(quoted)))
                }
                Val::Fval(f) => {
                    let text = decimal_literal(f);
                    if text.parse::<i64>().is_ok() {
                        return Ok(ast::Expr::Literal(ast::Literal::Numeric(text)));
                    }
                    Ok(ast::Expr::Cast {
                        expr: Box::new(ast::Expr::Literal(ast::Literal::String(format!(
                            "'{text}'"
                        )))),
                        type_name: Some(ast::Type {
                            namespace: None,
                            name: "numeric".to_string(),
                            size: None,
                            array_dimensions: 0,
                        }),
                    })
                }
                Val::Boolval(b) => Ok(ast::Expr::Cast {
                    expr: Box::new(ast::Expr::Literal(ast::Literal::Numeric(
                        if b { "1" } else { "0" }.to_string(),
                    ))),
                    type_name: Some(ast::Type {
                        namespace: None,
                        name: "boolean".to_string(),
                        size: None,
                        array_dimensions: 0,
                    }),
                }),
                _ => Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    "Unsupported constant type".to_string(),
                )),
            }
        } else {
            Err(ParseError::internal_error(
                "Empty constant value".to_string(),
            ))
        }
    }

    /// Whether `expr` is a number or a boolean as [Self::translate_const]
    /// writes it, with or without a sign. The text of such a constant gives
    /// its value, so the expression cannot fail. A cast that a user writes,
    /// such as `'1.5'::numeric`, is the same expression. A cast of other
    /// text, such as `'abc'::numeric` or `date '2020-01-01'`, is not such a
    /// constant: only the type knows if it accepts the text.
    pub fn is_constant_that_cannot_fail(expr: &ast::Expr) -> bool {
        let is_number = |expr: &ast::Expr| match expr {
            ast::Expr::Literal(ast::Literal::Numeric(_)) => true,
            ast::Expr::Cast {
                expr,
                type_name: Some(type_name),
            } if type_name.name == "numeric"
                && type_name.size.is_none()
                && type_name.array_dimensions == 0 =>
            {
                matches!(&**expr, ast::Expr::Literal(ast::Literal::String(quoted))
                    if is_decimal_number(quoted.trim_matches('\'')))
            }
            _ => false,
        };
        match expr {
            ast::Expr::Unary(
                ast::UnaryOperator::Positive | ast::UnaryOperator::Negative,
                operand,
            ) => is_number(operand),
            ast::Expr::Cast {
                expr,
                type_name: Some(type_name),
            } if type_name.name == "boolean"
                && type_name.size.is_none()
                && type_name.array_dimensions == 0 =>
            {
                matches!(&**expr, ast::Expr::Literal(ast::Literal::Numeric(value))
                    if value == "0" || value == "1")
            }
            _ => is_number(expr),
        }
    }

    fn translate_a_expr(&self, a_expr: View<'_, AExpr>) -> Result<ast::Expr, ParseError> {
        use pg_ast::AExprKind;

        match a_expr.kind() {
            AExprKind::AexprOp => {
                // Regular binary operators
                self.translate_binary_expr(a_expr)
            }
            AExprKind::AexprIn => {
                // IN operator
                self.translate_in_expr(a_expr)
            }
            AExprKind::AexprLike | AExprKind::AexprIlike => self.translate_like_expr(a_expr),
            AExprKind::AexprOpAny => self.translate_any_all_expr(a_expr, false),
            AExprKind::AexprOpAll => self.translate_any_all_expr(a_expr, true),
            AExprKind::AexprBetween => self.translate_between_expr(a_expr, false),
            AExprKind::AexprNotBetween => self.translate_between_expr(a_expr, true),
            AExprKind::AexprBetweenSym | AExprKind::AexprNotBetweenSym => {
                Err(ParseError::not_supported("BETWEEN SYMMETRIC")
                    .with_hint("Write (x BETWEEN a AND b OR x BETWEEN b AND a)."))
            }
            AExprKind::AexprDistinct => {
                // IS DISTINCT FROM → lhs IS NOT rhs
                let lhs = a_expr
                    .lexpr()
                    .ok_or_else(|| ParseError::internal_error("DISTINCT FROM: missing lhs"))?;
                let rhs = a_expr
                    .rexpr()
                    .ok_or_else(|| ParseError::internal_error("DISTINCT FROM: missing rhs"))?;
                Ok(ast::Expr::Binary(
                    Box::new(self.translate_operand(Some(lhs))?),
                    ast::Operator::IsNot,
                    Box::new(self.translate_operand(Some(rhs))?),
                ))
            }
            AExprKind::AexprNotDistinct => {
                // IS NOT DISTINCT FROM → lhs IS rhs
                let lhs = a_expr
                    .lexpr()
                    .ok_or_else(|| ParseError::internal_error("NOT DISTINCT FROM: missing lhs"))?;
                let rhs = a_expr
                    .rexpr()
                    .ok_or_else(|| ParseError::internal_error("NOT DISTINCT FROM: missing rhs"))?;
                Ok(ast::Expr::Binary(
                    Box::new(self.translate_operand(Some(lhs))?),
                    ast::Operator::Is,
                    Box::new(self.translate_operand(Some(rhs))?),
                ))
            }
            AExprKind::AexprNullif => {
                // NULLIF(a, b) → function call
                let mut args = Vec::new();
                if let Some(lexpr) = a_expr.lexpr() {
                    args.push(Box::new(self.translate_expr(Some(lexpr))?));
                }
                if let Some(rexpr) = a_expr.rexpr() {
                    args.push(Box::new(self.translate_expr(Some(rexpr))?));
                }
                Ok(ast::Expr::FunctionCall {
                    name: exact_name("NULLIF"),
                    distinctness: None,
                    args,
                    order_by: vec![],
                    within_group: vec![],
                    filter_over: ast::FunctionTail {
                        filter_clause: None,
                        over_clause: None,
                    },
                    schema_expr: Default::default(),
                })
            }
            AExprKind::AexprSimilar => {
                // SIMILAR TO → convert pattern to regex and use REGEXP
                // pg_query wraps the rhs in similar_to_escape(pattern[, escape_char])
                let op_name = a_expr
                    .name()
                    .first()
                    .and_then(|n| match n {
                        Some(NodeRef::String(s)) => Some(s.sval()),
                        _ => None,
                    })
                    .unwrap_or("~");
                let not = op_name == "!~";

                let lhs = a_expr
                    .lexpr()
                    .ok_or_else(|| ParseError::internal_error("SIMILAR TO: missing lhs"))?;

                let rhs_node = a_expr
                    .rexpr()
                    .ok_or_else(|| ParseError::internal_error("SIMILAR TO: missing rhs"))?;

                // A literal pattern becomes a literal regex, which also works in
                // index expressions, where frontend functions cannot.
                let regex_rhs = if let Some((pattern, escape)) =
                    similar_to_literal_args(Some(rhs_node))
                {
                    let regex = similar_to_regex(pattern, escape)?;
                    ast::Expr::Literal(ast::Literal::String(format!(
                        "'{}'",
                        regex.replace('\'', "''")
                    )))
                } else if self.translating_index.get() {
                    return Err(ParseError::sqlstate(ERRCODE_FEATURE_NOT_SUPPORTED,
                        "CREATE INDEX supports SIMILAR TO only with a string-literal pattern and ESCAPE".to_string(),
                    ));
                } else {
                    // The frontend's similar_to_escape() converts the pattern at run time.
                    self.translate_operand(Some(rhs_node))?
                };

                Ok(ast::Expr::Like {
                    lhs: Box::new(self.translate_operand(Some(lhs))?),
                    not,
                    op: ast::LikeOperator::Regexp,
                    rhs: Box::new(regex_rhs),
                    escape: None,
                })
            }
        }
    }

    fn translate_binary_expr(&self, a_expr: View<'_, AExpr>) -> Result<ast::Expr, ParseError> {
        let names = extract_key_columns(a_expr.name())?;
        if names.is_empty() {
            return Err(ParseError::internal_error(
                "Missing operator name".to_string(),
            ));
        }
        let op_name = match unqualified_name(&names, is_pg_catalog) {
            Some(name) => name.clone(),
            None => {
                return Err(ParseError::not_supported(
                    "an operator qualified with a schema other than pg_catalog",
                ))
            }
        };
        let op_name = op_name.as_str();

        // Handle unary operators (no left expression)
        if a_expr.lexpr().is_none() {
            let rhs = a_expr
                .rexpr()
                .ok_or_else(|| ParseError::internal_error("Missing right expression"))?;
            let operand = self.translate_operand(Some(rhs))?;
            return match op_name {
                "+" => Ok(ast::Expr::Unary(
                    ast::UnaryOperator::Positive,
                    Box::new(operand),
                )),
                "-" => Ok(ast::Expr::Unary(
                    ast::UnaryOperator::Negative,
                    Box::new(operand),
                )),
                "~" => Ok(ast::Expr::Unary(
                    ast::UnaryOperator::BitwiseNot,
                    Box::new(operand),
                )),
                _ => Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("Unsupported unary operator: {op_name}"),
                )),
            };
        }

        // Translate left and right expressions
        let left = Box::new(self.translate_operand(Some(a_expr.lexpr().unwrap()))?);

        let right = if let Some(rexpr) = a_expr.rexpr() {
            Box::new(self.translate_operand(Some(rexpr))?)
        } else {
            return Err(ParseError::internal_error(
                "Missing right expression".to_string(),
            ));
        };

        let right = if matches!(op_name, "~*" | "!~*") {
            Box::new(ast::Expr::Binary(
                Box::new(ast::Expr::Literal(ast::Literal::String(
                    "'(?i)'".to_string(),
                ))),
                ast::Operator::Concat,
                right,
            ))
        } else {
            right
        };

        // Handle regex operators (~, !~) which map to REGEXP expressions
        match op_name {
            "~" => {
                return Ok(ast::Expr::Like {
                    lhs: left,
                    not: false,
                    op: ast::LikeOperator::Regexp,
                    rhs: right,
                    escape: None,
                });
            }
            "!~" => {
                return Ok(ast::Expr::Like {
                    lhs: left,
                    not: true,
                    op: ast::LikeOperator::Regexp,
                    rhs: right,
                    escape: None,
                });
            }
            "~*" => {
                return Ok(ast::Expr::Like {
                    lhs: left,
                    not: false,
                    op: ast::LikeOperator::Regexp,
                    rhs: right,
                    escape: None,
                });
            }
            "!~*" => {
                return Ok(ast::Expr::Like {
                    lhs: left,
                    not: true,
                    op: ast::LikeOperator::Regexp,
                    rhs: right,
                    escape: None,
                });
            }
            _ => {}
        }

        // PostgreSQL has these operators only for json and jsonb, so they run
        // the frontend's functions. SQLite's -> and ->> read a text key such
        // as '$.a' as a JSON path, take the first of two equal keys, and give
        // numbers and booleans as SQL values instead of text. SQLite has no
        // #>, #>>, ?, ?| or ?&.
        let json_function = match op_name {
            "->" => Some("jsonb_field"),
            "->>" => Some("jsonb_field_text"),
            "#>" => Some("jsonb_extract_path_op"),
            "#>>" => Some("jsonb_extract_path_text_op"),
            "?" => Some("jsonb_exists"),
            "?|" => Some("jsonb_exists_any"),
            "?&" => Some("jsonb_exists_all"),
            _ => None,
        };
        if let Some(func_name) = json_function {
            // An index expression and a generation expression can use only
            // core functions.
            if self.translating_index.get() {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("CREATE INDEX does not support the {op_name} operator"),
                ));
            }
            if self.generation_expression_table.borrow().is_some() {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("a generated column does not support the {op_name} operator"),
                ));
            }
            // FIXME(pg-catalog): This hand-codes the right operand type of the pg_operator entry `jsonb ? text` with a cast, so that a parameter that the server binds as a number, such as 1, is read as text, as PostgreSQL reads a parameter of type unknown for a text operand. A lookup in pg_operator by the types of the operands, in an expression tree that carries PostgreSQL types, replaces this.
            // The functions of ?|, ?&, #> and #>> read their text array
            // operand themselves. A cast to a text array would also accept an
            // array of numbers, which PostgreSQL rejects.
            let key = if op_name == "?" {
                text_cast(*right)
            } else {
                *right
            };
            // FIXME(pg-catalog): PostgreSQL refuses a string literal or NULL without a type as the left operand of `->` and `#>` with 42725, because json and jsonb both have the operator. tursopg reads it as json, so that the result has a type and a comparison of the result is checked. Operator resolution in pg_operator replaces this.
            let document = match *left {
                literal @ ast::Expr::Literal(ast::Literal::String(_) | ast::Literal::Null)
                    if matches!(op_name, "->" | "#>") =>
                {
                    ast::Expr::Cast {
                        expr: Box::new(literal),
                        type_name: Some(ast::Type {
                            namespace: None,
                            name: "json".to_string(),
                            size: None,
                            array_dimensions: 0,
                        }),
                    }
                }
                left => left,
            };
            return Ok(function_call(func_name, vec![document, key]));
        }

        // Map PostgreSQL operators to Turso operators
        let binary_op = match op_name {
            "=" => ast::Operator::Equals,
            "!=" | "<>" => ast::Operator::NotEquals,
            "<" => ast::Operator::Less,
            "<=" => ast::Operator::LessEquals,
            ">" => ast::Operator::Greater,
            ">=" => ast::Operator::GreaterEquals,
            "+" => ast::Operator::Add,
            "-" => ast::Operator::Subtract,
            "*" => ast::Operator::Multiply,
            "/" => ast::Operator::Divide,
            "%" => ast::Operator::Modulus,
            "||" => ast::Operator::Concat,
            "&" => ast::Operator::BitwiseAnd,
            "|" => ast::Operator::BitwiseOr,
            "<<" => ast::Operator::LeftShift,
            ">>" => ast::Operator::RightShift,
            "AND" => ast::Operator::And,
            "OR" => ast::Operator::Or,
            // PostgreSQL has @> and <@ for arrays and for jsonb, and only the
            // type of an operand tells which one runs. Only core knows the
            // types, so core chooses. `a <@ b` is `b @> a`.
            //
            // A generation expression and an index expression can use only
            // core functions, so they keep the array function. Thus the values
            // that such a column or index stored before also stay the same.
            "@>" | "<@"
                if self.generation_expression_table.borrow().is_none()
                    && !self.translating_index.get() =>
            {
                let (lhs, rhs) = if op_name == "@>" {
                    (left, right)
                } else {
                    (right, left)
                };
                return Ok(ast::Expr::Binary(lhs, ast::Operator::ArrayContains, rhs));
            }
            "&&" if self.generation_expression_table.borrow().is_none()
                && !self.translating_index.get() =>
            {
                return Ok(ast::Expr::Binary(left, ast::Operator::ArrayOverlap, right));
            }
            "@>" | "<@" | "&&" => {
                let (func_name, args) = match op_name {
                    "@>" => ("array_contains_all", vec![left, right]),
                    "<@" => ("array_contains_all", vec![right, left]), // swap: b contains all of a
                    "&&" => ("array_overlap", vec![left, right]),
                    _ => unreachable!(),
                };
                return Ok(ast::Expr::FunctionCall {
                    name: exact_name(func_name),
                    distinctness: None,
                    args,
                    order_by: vec![],
                    within_group: vec![],
                    filter_over: ast::FunctionTail {
                        filter_clause: None,
                        over_clause: None,
                    },
                    schema_expr: Default::default(),
                });
            }
            _ => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("Unsupported operator: {op_name}"),
                ));
            }
        };

        Ok(ast::Expr::Binary(left, binary_op, right))
    }

    fn translate_in_expr(&self, a_expr: View<'_, AExpr>) -> Result<ast::Expr, ParseError> {
        // Get the left expression (the column/expression being tested)
        let lhs = if let Some(lexpr) = a_expr.lexpr() {
            Box::new(self.translate_operand(Some(lexpr))?)
        } else {
            return Err(ParseError::internal_error(
                "Missing left expression for IN operator".to_string(),
            ));
        };

        // Get the right expression (should be a list)
        let rhs = if let Some(rexpr) = a_expr.rexpr() {
            match Some(rexpr) {
                Some(NodeRef::List(list)) => {
                    let mut values = Vec::new();
                    for item in list.items() {
                        values.push(Box::new(self.translate_expr(item)?));
                    }
                    values
                }
                _ => {
                    return Err(ParseError::internal_error(
                        "Expected list for IN operator right side".to_string(),
                    ));
                }
            }
        } else {
            return Err(ParseError::internal_error(
                "Missing right expression for IN operator".to_string(),
            ));
        };

        // Check if it's NOT IN
        let not = a_expr
            .name()
            .first()
            .flatten()
            .map(|node| matches!(node, NodeRef::String(s) if s.sval() == "<>"))
            .unwrap_or(false);

        Ok(ast::Expr::InList { lhs, not, rhs })
    }

    /// Translate `<lhs> <op> ANY(<array>)` / `<lhs> <op> ALL(<array>)`.
    /// Only the membership forms are supported: `= ANY` (IN) and `<> ALL`
    /// (NOT IN); other operators error as not supported. A literal ARRAY[...]
    /// operand lowers to IN/NOT IN. Any other operand (bound parameter, column,
    /// expression) lowers to array_contains(array, elem). `= ANY(<subquery>)`
    /// parses as a SubLink and lowers to InSelect, so it never reaches here.
    fn translate_any_all_expr(
        &self,
        a_expr: View<'_, AExpr>,
        is_all: bool,
    ) -> Result<ast::Expr, ParseError> {
        let kw = if is_all { "ALL" } else { "ANY" };
        let names = extract_key_columns(a_expr.name())?;
        if names.is_empty() {
            return Err(ParseError::internal_error(format!(
                "{kw}: missing operator name"
            )));
        }
        let Some(op_name) = unqualified_name(&names, is_pg_catalog) else {
            return Err(ParseError::not_supported(
                "an operator qualified with a schema other than pg_catalog",
            ));
        };

        // The PG lexer rewrites != to <>.
        let not = match (op_name.as_str(), is_all) {
            ("=", false) => false,
            ("<>", true) => true,
            _ => {
                let hint = if is_all {
                    "Write NOT EXISTS (SELECT 1 FROM unnest(array) AS v(x) WHERE (expr op x) IS NOT TRUE). It returns false where ALL returns NULL, so the result differs under NOT and in a select list."
                } else {
                    "Write EXISTS (SELECT 1 FROM unnest(array) AS v(x) WHERE expr op x). It returns false where ANY returns NULL, so the result differs under NOT and in a select list."
                };
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("{op_name} {kw} (array) is not supported"),
                )
                .with_hint(hint));
            }
        };

        let lhs_node = a_expr
            .lexpr()
            .ok_or_else(|| ParseError::internal_error(format!("{kw}: missing lhs")))?;
        let rhs_node = a_expr
            .rexpr()
            .ok_or_else(|| ParseError::internal_error(format!("{kw}: missing rhs")))?;
        let lhs = self.translate_operand(Some(lhs_node))?;

        let is_array_constructor =
            |element: Option<NodeRef<'_>>| matches!(element, Some(NodeRef::AArrayExpr(_)));
        if let NodeRef::AArrayExpr(arr) = rhs_node {
            if arr.elements().iter().any(is_array_constructor) {
                return self.translate_array_membership(lhs, Some(rhs_node), not);
            }
            let rhs = arr
                .elements()
                .iter()
                .map(|e| Ok(Box::new(self.translate_expr(e)?)))
                .collect::<Result<Vec<_>, ParseError>>()?;
            return Ok(ast::Expr::InList {
                lhs: Box::new(lhs),
                not,
                rhs,
            });
        }

        self.translate_array_membership(lhs, Some(rhs_node), not)
    }

    fn translate_array_membership(
        &self,
        lhs: ast::Expr,
        rhs_node: Option<NodeRef<'_>>,
        not: bool,
    ) -> Result<ast::Expr, ParseError> {
        let array = self.translate_expr(rhs_node)?;
        let call = ast::Expr::FunctionCall {
            name: exact_name("array_contains"),
            distinctness: None,
            args: vec![Box::new(array), Box::new(lhs)],
            order_by: vec![],
            within_group: vec![],
            filter_over: ast::FunctionTail {
                filter_clause: None,
                over_clause: None,
            },
            schema_expr: Default::default(),
        };
        Ok(if not {
            ast::Expr::Unary(ast::UnaryOperator::Not, Box::new(call))
        } else {
            call
        })
    }

    fn translate_like_expr(&self, a_expr: View<'_, AExpr>) -> Result<ast::Expr, ParseError> {
        let op_name = a_expr
            .name()
            .first()
            .and_then(|n| match n {
                Some(NodeRef::String(s)) => Some(s.sval()),
                _ => None,
            })
            .ok_or_else(|| ParseError::internal_error("Missing LIKE operator name".to_string()))?;

        let (not, ignore_case) = match op_name {
            "~~" => (false, false),
            "!~~" => (true, false),
            "~~*" => (false, true),
            "!~~*" => (true, true),
            _ => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("Unsupported LIKE operator: {op_name}"),
                ));
            }
        };

        let Some(lexpr) = a_expr.lexpr() else {
            return Err(ParseError::internal_error(
                "Missing left expression for LIKE operator".to_string(),
            ));
        };
        let Some(rexpr) = a_expr.rexpr() else {
            return Err(ParseError::internal_error(
                "Missing right expression for LIKE operator".to_string(),
            ));
        };
        let lhs = self.translate_operand(Some(lexpr))?;

        // The dialect chooses the function that runs `~~` for the types of the
        // operands: SQLite's own LIKE ignores case and has no default escape
        // character.
        let rhs = self.translate_operand(Some(rexpr))?;
        if self.translating_index.get()
            && matches!(&rhs, ast::Expr::FunctionCall { name, .. } if name.as_str().eq_ignore_ascii_case("like_escape"))
        {
            return Err(ParseError::sqlstate(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                "CREATE INDEX does not support LIKE with ESCAPE".to_string(),
            ));
        }
        if ignore_case {
            let call = function_call("~~*", vec![lhs, rhs]);
            return Ok(if not {
                ast::Expr::Unary(ast::UnaryOperator::Not, Box::new(call))
            } else {
                call
            });
        }
        Ok(ast::Expr::Like {
            lhs: Box::new(lhs),
            not,
            op: ast::LikeOperator::Like,
            rhs: Box::new(rhs),
            escape: None,
        })
    }

    fn translate_between_expr(
        &self,
        a_expr: View<'_, AExpr>,
        not: bool,
    ) -> Result<ast::Expr, ParseError> {
        // BETWEEN: lexpr is the test expression, rexpr is a List of [low, high]
        let lhs = a_expr
            .lexpr()
            .ok_or_else(|| ParseError::internal_error("BETWEEN: missing test expression"))?;
        let lhs = self.translate_operand(Some(lhs))?;

        let rexpr = a_expr
            .rexpr()
            .ok_or_else(|| ParseError::internal_error("BETWEEN: missing range"))?;
        let items = match Some(rexpr) {
            Some(NodeRef::List(list)) => list.items(),
            _ => {
                return Err(ParseError::internal_error(
                    "BETWEEN: expected list for range",
                ));
            }
        };
        if items.len() != 2 {
            return Err(ParseError::internal_error(
                "BETWEEN: expected exactly 2 range bounds",
            ));
        }
        let start = self.translate_operand(items.first().flatten())?;
        let end = self.translate_operand(items.get(1).flatten())?;

        Ok(ast::Expr::Between {
            lhs: Box::new(lhs),
            not,
            start: Box::new(start),
            end: Box::new(end),
        })
    }

    /// The expression that a call of a function with the body `source`
    /// computes: the one expression the body selects, cast to `return_type`.
    fn translate_function_body(
        &self,
        source: &str,
        return_type: View<'_, TypeName>,
    ) -> Result<ast::Expr, ParseError> {
        use pg_ast::SetOperation;

        let unsupported = || {
            ParseError::not_supported("a function body that is not one SELECT of one expression")
        };
        let parse_result = crate::parse(source)?;
        let statements: Vec<_> = parse_result.statements().collect();
        let [statement] = statements.as_slice() else {
            return Err(unsupported());
        };
        let Some(NodeRef::SelectStmt(select)) = statement.stmt() else {
            return Err(unsupported());
        };
        let has_other_clauses = !select.from_clause().is_empty()
            || select.where_clause().is_some()
            || !select.group_clause().is_empty()
            || select.having_clause().is_some()
            || !select.window_clause().is_empty()
            || !select.distinct_clause().is_empty()
            || !select.values_lists().is_empty()
            || !select.sort_clause().is_empty()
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
        let [target] = targets.as_slice() else {
            return Err(unsupported());
        };
        if is_bare_star(*target) {
            return Err(unsupported());
        }
        let Some(NodeRef::ResTarget(target)) = target else {
            return Err(unsupported());
        };
        let value = target.val().ok_or_else(unsupported)?;
        // A body that already ends in a cast to the return type needs no
        // second one.
        let is_cast_to_return_type = matches!(
            value,
            NodeRef::TypeCast(cast) if cast.type_name().is_some_and(|type_name| {
                pg_ast::walk::equal_exact(
                    type_name.ast(),
                    type_name.id().node(),
                    return_type.ast(),
                    return_type.id().node(),
                )
            })
        );
        if is_cast_to_return_type {
            return self.translate_expr(Some(value));
        }
        // FIXME(pg-catalog): The body is cast to the return type with an explicit cast, so a body of another type is accepted: `RETURNS int AS 'SELECT ''abc''::text'` is created, and a call fails when the text is not a number. PostgreSQL's check_sql_fn_retval accepts the body only when its type is the return type or has an implicit or assignment cast to it (pg_cast.castcontext 'i' or 'a'), and fails with 42P13 "return type mismatch" otherwise; there is no such cast from text to integer. An expression tree that carries PostgreSQL types, with the casts of pg_cast, replaces the explicit cast.
        self.translate_cast(value, Some(return_type))
    }

    fn translate_func_call(&self, func_call: View<'_, FuncCall>) -> Result<ast::Expr, ParseError> {
        let func_name = function_name(func_call.funcname())?;
        self.note_catalog_qualified_call(func_call);
        if self
            .is_internal_function
            .as_ref()
            .is_some_and(|is_internal| is_internal(&func_name.to_ascii_lowercase()))
        {
            return Err(ParseError::sqlstate(
                ERRCODE_UNDEFINED_FUNCTION,
                format!("function {func_name} does not exist"),
            ));
        }
        if func_call.agg_star()
            && self
                .is_scalar_function
                .as_ref()
                .is_some_and(|is_scalar| is_scalar(&func_name))
        {
            return Err(star_argument_error(func_call.funcname()));
        }
        if self
            .set_returning_function(&func_name, func_call.args().len())?
            .is_some()
        {
            return Err(ParseError::not_supported(format!(
                "the set-returning function {func_name} in this place"
            ))
            .with_hint("Call the function in FROM."));
        }
        if is_operator_function_of_time(&func_name) {
            return Err(ParseError::not_supported(format!("{func_name}()")));
        }
        if let Some(result_type) = datetime_result_type(&func_name) {
            // tursopg implements none of the functions that the table lists
            // for a date or an interval, and SQLite's date() would run in
            // place of `date`.
            if result_type == "date" || result_type == "interval" {
                let error = ParseError::not_supported(format!("{func_name}()"));
                return Err(if func_name.eq_ignore_ascii_case("date") {
                    error.with_hint("Cast to date: x::date.")
                } else {
                    error
                });
            }
            check_type_is_supported(result_type, 0)?;
        }
        if func_name.eq_ignore_ascii_case("substring")
            && func_call.args().get(1).is_some_and(is_text_pattern)
        {
            return Err(ParseError::not_supported(
                "substring() with a regular expression or SIMILAR pattern",
            ));
        }
        // A call with another number of arguments finds no function, which is
        // the error PostgreSQL reports first.
        if polymorphic_argument_counts(&func_name)
            .is_some_and(|counts| counts.contains(&func_call.args().len()))
            && is_untyped_literal(func_call.args().get(0).flatten())
        {
            return Err(ParseError::sqlstate(
                ERRCODE_DATATYPE_MISMATCH,
                "could not determine polymorphic type because input has type unknown",
            ));
        }
        if func_call.func_variadic() {
            return Err(ParseError::not_supported("a VARIADIC function argument")
                .with_hint("Pass the array elements as separate arguments."));
        }

        // Translate FILTER clause
        let filter_clause = if let Some(ref filter) = func_call.agg_filter() {
            Some(Box::new(self.translate_expr(Some(*filter))?))
        } else {
            None
        };

        // Translate OVER clause (window function)
        let over_clause = if let Some(ref window_def) = func_call.over() {
            Some(Box::new(self.translate_window_def(*window_def)?))
        } else {
            None
        };

        let filter_over = ast::FunctionTail {
            filter_clause,
            over_clause,
        };

        // COUNT(*) and similar aggregate star calls
        if func_call.agg_star() {
            return Ok(ast::Expr::FunctionCallStar {
                name: exact_name(func_name),
                filter_over,
                schema_expr: Default::default(),
            });
        }

        // Translate function arguments. `t.*` is the row of table t. For a
        // function that takes a row, the engine makes a record of its columns.
        let mut args = func_call
            .args()
            .iter()
            .map(|arg| match table_star(arg) {
                Some(table) if takes_row(&func_name) => Ok(Box::new(ast::Expr::Qualified(
                    exact_name(table),
                    exact_name("*"),
                ))),
                _ => Ok(Box::new(self.translate_expr(arg)?)),
            })
            .collect::<Result<Vec<_>, ParseError>>()?;
        if crate::takes_sequence_name(&func_name, args.len()) {
            if let Some(name) = args.first_mut() {
                if let ast::Expr::Cast {
                    expr,
                    type_name: Some(type_name),
                } = name.as_ref()
                {
                    if type_name.name.eq_ignore_ascii_case("regclass")
                        && matches!(**expr, ast::Expr::Literal(ast::Literal::String(_)))
                    {
                        *name = expr.clone();
                    }
                }
            }
        }
        // FIXME(pg-catalog): This hand-codes the first entry of proargtypes of jsonb_extract_path in pg_proc, which is jsonb: PostgreSQL reads a string literal or NULL without a type there as jsonb. Function resolution in pg_proc replaces this.
        if func_name.eq_ignore_ascii_case("jsonb_extract_path") {
            if let Some(document) = args.first_mut() {
                if matches!(
                    **document,
                    ast::Expr::Literal(ast::Literal::String(_) | ast::Literal::Null)
                ) {
                    *document = Box::new(ast::Expr::Cast {
                        expr: document.clone(),
                        type_name: Some(ast::Type {
                            namespace: None,
                            name: "jsonb".to_string(),
                            size: None,
                            array_dimensions: 0,
                        }),
                    });
                }
            }
        }

        let distinctness = if func_call.agg_distinct() {
            Some(ast::Distinctness::Distinct)
        } else {
            None
        };

        if func_call.agg_filter().is_none() && func_call.over().is_none() {
            if let Some(description) = description_lookup(&func_name, &args) {
                let unsupported_use = if self.translating_index.get() {
                    Some("in an index")
                } else if self.translating_table_definition.get() {
                    Some("in a table definition")
                } else if has_aggregate_outside_subqueries(func_call.args()) {
                    Some("of an aggregate or window function")
                } else {
                    None
                };
                if let Some(unsupported_use) = unsupported_use {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        format!("{func_name} {unsupported_use} is not supported"),
                    ));
                }
                return Ok(description);
            }
        }

        // FIXME(pg-catalog): This hand-codes the pg_proc functions named after a type (float8, float4, int4, int2, int8, bool, text) as casts. Function resolution in pg_proc, which finds the cast functions of pg_cast, replaces this.
        // PG type-cast functions: float8(x) → CAST(x AS REAL), int4(x) → CAST(x AS int4), etc.
        let cast_type = match func_name.to_uppercase().as_str() {
            "FLOAT8" => Some("float8"),
            "FLOAT4" => Some("float4"),
            "INT2" => Some("smallint"),
            "INT4" => Some("int4"),
            "INT8" => Some("bigint"),
            "BOOL" => Some("BOOLEAN"),
            "TEXT" => Some("TEXT"),
            _ => None,
        };
        if let Some(type_name) = cast_type {
            if args.len() == 1 {
                if distinctness.is_some()
                    || filter_over.filter_clause.is_some()
                    || filter_over.over_clause.is_some()
                    || !func_call.agg_order().is_empty()
                {
                    // PostgreSQL refuses these clauses on a function that is
                    // not an aggregate or window function.
                    return Err(ParseError::sqlstate(
                        ERRCODE_WRONG_OBJECT_TYPE,
                        format!(
                            "DISTINCT, ORDER BY, FILTER or OVER on {func_name}() is not supported"
                        ),
                    ));
                }
                let mut operand = args.into_iter().next().unwrap();
                if func_name.eq_ignore_ascii_case("int8") {
                    operand = Box::new(int8_cast_operand(
                        func_call.args().get(0).flatten(),
                        *operand,
                    ));
                }
                return Ok(ast::Expr::Cast {
                    expr: operand,
                    type_name: Some(ast::Type {
                        namespace: None,
                        name: type_name.to_string(),
                        size: None,
                        array_dimensions: 0,
                    }),
                });
            }
        }

        let translated_order = self.translate_order_by(func_call.agg_order())?;
        let (order_by, within_group) = if func_call.agg_within_group() {
            let within_group = translated_order
                .into_iter()
                .map(|column| ast::SortedColumn {
                    nulls: None,
                    ..column
                })
                .collect();
            (vec![], within_group)
        } else {
            (translated_order, vec![])
        };

        let args = if func_call.agg_within_group()
            && ["percentile_cont", "percentile_disc"]
                .iter()
                .any(|name| func_name.eq_ignore_ascii_case(name))
        {
            args.into_iter()
                .map(|fraction| {
                    if matches!(*fraction, ast::Expr::Array { .. }) {
                        return fraction;
                    }
                    Box::new(ast::Expr::Cast {
                        expr: fraction,
                        type_name: Some(ast::Type {
                            namespace: None,
                            name: "float8".to_string(),
                            size: None,
                            array_dimensions: 0,
                        }),
                    })
                })
                .collect()
        } else {
            args
        };

        Ok(ast::Expr::FunctionCall {
            name: exact_name(func_name),
            distinctness,
            args,
            order_by,
            within_group,
            filter_over,
            schema_expr: Default::default(),
        })
    }

    /// Records `call` for [`TranslateResult::catalog_qualified_calls`] when
    /// its name is written with the schema pg_catalog.
    // FIXME(pg-search-path): A function call of the translated statement names
    // no schema when the statement names pg_catalog, so it finds a function of
    // the search path too. Keeping the schema in the call, for the lookup to
    // search only pg_catalog, would replace this list.
    fn note_catalog_qualified_call(&self, call: View<'_, FuncCall>) {
        let names: Vec<_> = call.funcname().iter().collect();
        let [schema, name] = names.as_slice() else {
            return;
        };
        let (Some(NodeRef::String(schema)), Some(NodeRef::String(name))) = (schema, name) else {
            return;
        };
        if is_pg_catalog(schema.sval()) {
            self.catalog_qualified_calls
                .borrow_mut()
                .push((name.sval().to_string(), call.args().len()));
        }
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
            .map(|node| Ok(Box::new(self.translate_expr(node)?)))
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

        let start = if frame_options & START_UNBOUNDED_PRECEDING != 0 {
            ast::FrameBound::UnboundedPreceding
        } else if frame_options & START_CURRENT_ROW != 0 {
            ast::FrameBound::CurrentRow
        } else if frame_options & START_OFFSET_PRECEDING != 0 {
            let expr = start_offset
                .as_ref()
                .map(|n| self.translate_expr(Some(*n)))
                .transpose()?
                .unwrap_or_else(|| ast::Expr::Literal(ast::Literal::Numeric("1".into())));
            ast::FrameBound::Preceding(Box::new(expr))
        } else if frame_options & START_OFFSET_FOLLOWING != 0 {
            let expr = start_offset
                .as_ref()
                .map(|n| self.translate_expr(Some(*n)))
                .transpose()?
                .unwrap_or_else(|| ast::Expr::Literal(ast::Literal::Numeric("1".into())));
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
                let expr = end_offset
                    .as_ref()
                    .map(|n| self.translate_expr(Some(*n)))
                    .transpose()?
                    .unwrap_or_else(|| ast::Expr::Literal(ast::Literal::Numeric("1".into())));
                ast::FrameBound::Preceding(Box::new(expr))
            } else if frame_options & END_OFFSET_FOLLOWING != 0 {
                let expr = end_offset
                    .as_ref()
                    .map(|n| self.translate_expr(Some(*n)))
                    .transpose()?
                    .unwrap_or_else(|| ast::Expr::Literal(ast::Literal::Numeric("1".into())));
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
            Some(Box::new(self.translate_expr(Some(arg))?))
        } else {
            None
        };

        // Translate WHEN/THEN pairs
        let mut when_then_pairs = Vec::new();
        for arg in case_expr.args() {
            match arg {
                Some(NodeRef::CaseWhen(case_when)) => {
                    let when_expr = if let Some(expr) = case_when.expr() {
                        Box::new(self.translate_expr(Some(expr))?)
                    } else {
                        return Err(ParseError::internal_error(
                            "CASE WHEN missing condition".to_string(),
                        ));
                    };
                    let then_expr = if let Some(result) = case_when.result() {
                        Box::new(self.translate_expr(Some(result))?)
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
            Some(Box::new(self.translate_expr(Some(defresult))?))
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

        let exprs: Vec<Box<ast::Expr>> = group_clause
            .iter()
            .map(|node| Ok(Box::new(self.translate_expr(node)?)))
            .collect::<Result<Vec<_>, ParseError>>()?;

        let having = if let Some(having_node) = having_clause {
            Some(Box::new(self.translate_expr(Some(having_node))?))
        } else {
            None
        };

        Ok(Some(GroupBy { exprs, having }))
    }

    fn translate_sublink(&self, sub_link: View<'_, SubLink>) -> Result<ast::Expr, ParseError> {
        use pg_ast::SubLinkType;

        let subselect_node = sub_link
            .subselect()
            .ok_or_else(|| ParseError::internal_error("SubLink missing subselect".to_string()))?;
        let select_stmt = match Some(subselect_node) {
            Some(NodeRef::SelectStmt(s)) => s,
            _ => {
                return Err(ParseError::internal_error(
                    "SubLink subselect is not a SelectStmt".to_string(),
                ));
            }
        };
        let select = Box::new(match sub_link.sub_link_type() {
            SubLinkType::ExistsSublink => self.translate_exists_subquery(select_stmt)?,
            _ => self.translate_select(select_stmt)?,
        });

        match sub_link.sub_link_type() {
            SubLinkType::ExistsSublink => Ok(ast::Expr::Exists(select)),
            SubLinkType::ExprSublink | SubLinkType::MultiexprSublink => {
                Ok(ast::Expr::Subquery(select))
            }
            SubLinkType::ArraySublink => Ok(Self::translate_array_subquery(*select)),
            SubLinkType::AnySublink => {
                let op = extract_key_columns(sub_link.oper_name())?;
                let is_equality =
                    op.is_empty() || unqualified_name(&op, is_pg_catalog).is_some_and(|o| o == "=");
                if !is_equality {
                    return Err(ParseError::not_supported(format!(
                        "{} ANY/SOME (subquery)",
                        op.last().map(String::as_str).unwrap_or_default()
                    ))
                    .with_hint("Write EXISTS (SELECT 1 FROM ... WHERE x op column). It returns false where ANY returns NULL, so the result differs under NOT and in a select list."));
                }
                // ANY/IN subquery: testexpr IN (SELECT ...)
                let test_node = sub_link.testexpr().ok_or_else(|| {
                    ParseError::internal_error("ANY SubLink missing testexpr".to_string())
                })?;
                let lhs = self.translate_operand(Some(test_node))?;
                Ok(ast::Expr::InSelect {
                    lhs: Box::new(lhs),
                    not: false,
                    rhs: select,
                })
            }
            SubLinkType::AllSublink => {
                let op = extract_key_columns(sub_link.oper_name())?;
                Err(ParseError::not_supported(format!(
                    "{} ALL (subquery)",
                    op.last().map(String::as_str).unwrap_or_default()
                ))
                .with_hint("Write NOT EXISTS (SELECT 1 FROM ... WHERE (x op column) IS NOT TRUE). It returns false where ALL returns NULL, so the result differs under NOT and in a select list."))
            }
            SubLinkType::RowcompareSublink => Err(ParseError::not_supported(
                "a row comparison with a subquery",
            )),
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

    fn translate_array_subquery(select: ast::Select) -> ast::Expr {
        // PostgreSQL: ARRAY(SELECT v FROM items ORDER BY v LIMIT 2)
        // Becomes this scalar subquery in the Turso AST:
        // (
        //     WITH _turso_array_rows(_turso_array_value) AS MATERIALIZED (
        //         SELECT v FROM items ORDER BY v LIMIT 2
        //     )
        //     SELECT coalesce(array_agg(_turso_array_value), array())
        //     FROM _turso_array_rows
        // )
        // array() constructs an empty array when the query returns no rows.
        let query = select.to_string().to_ascii_lowercase();
        let mut table_name = "_turso_array_rows".to_owned();
        while query.contains(&table_name) {
            table_name.push('_');
        }
        let table = exact_name(table_name);
        let column = exact_name("_turso_array_value");
        let call = |name: &str, args: Vec<Box<ast::Expr>>| ast::Expr::FunctionCall {
            name: exact_name(name),
            distinctness: None,
            args,
            order_by: vec![],
            within_group: vec![],
            filter_over: ast::FunctionTail {
                filter_clause: None,
                over_clause: None,
            },
            schema_expr: Default::default(),
        };

        ast::Expr::Subquery(Box::new(ast::Select {
            with: Some(ast::With {
                recursive: false,
                ctes: vec![ast::CommonTableExpr {
                    tbl_name: table.clone(),
                    columns: vec![ast::IndexedColumn {
                        col_name: column.clone(),
                        collation_name: None,
                        order: None,
                    }],
                    materialized: ast::Materialized::Yes,
                    select,
                }],
            }),
            body: ast::SelectBody {
                select: ast::OneSelect::Select {
                    distinctness: None,
                    columns: vec![ast::ResultColumn::Expr(
                        Box::new(call(
                            "coalesce",
                            vec![
                                Box::new(call("array_agg", vec![Box::new(ast::Expr::Id(column))])),
                                Box::new(call("array", vec![])),
                            ],
                        )),
                        None,
                    )],
                    from: Some(ast::FromClause {
                        select: Box::new(ast::SelectTable::Table(
                            ast::QualifiedName::single(table),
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
        }))
    }

    fn translate_with_clause(
        &self,
        with_clause: Option<View<'_, WithClause>>,
    ) -> Result<Option<ast::With>, ParseError> {
        let with_clause = match with_clause {
            Some(w) => w,
            None => return Ok(None),
        };

        let mut ctes = Vec::new();
        for cte_node in with_clause.ctes() {
            let cte = match cte_node {
                Some(NodeRef::CommonTableExpr(cte)) => cte,
                _ => {
                    return Err(ParseError::internal_error(
                        "Expected CommonTableExpr in WITH clause",
                    ));
                }
            };

            let tbl_name = exact_name(cte.ctename().unwrap_or_default());

            // PostgreSQL checks the form of a recursive query before it
            // analyzes the query and its SEARCH and CYCLE clauses, also when
            // no query reads the CTE.
            if with_clause.recursive() {
                if let Some(error) = recursive_cte_error(cte) {
                    return Err(error);
                }
            }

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
            let select = match Some(cte_query) {
                Some(NodeRef::SelectStmt(select_stmt)) => self.translate_select(select_stmt)?,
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

    fn translate_limit(
        &self,
        limit_count: Option<NodeRef<'_>>,
        limit_offset: Option<NodeRef<'_>>,
    ) -> Result<Option<ast::Limit>, ParseError> {
        let count = match limit_count {
            Some(node) => self.translate_limit_value(Some(node), "LIMIT", "-1")?,
            None => None,
        };

        // OFFSET NULL stays in the query as OFFSET 0: it skips no row, but
        // EXISTS evaluates the result columns of a query with OFFSET
        // (simplify_EXISTS_query).
        let offset = match limit_offset {
            Some(node) => Some(
                self.translate_limit_value(Some(node), "OFFSET", "0")?
                    .unwrap_or_else(|| {
                        Box::new(ast::Expr::Literal(ast::Literal::Numeric("0".into())))
                    }),
            ),
            None => None,
        };

        match (count, offset) {
            (Some(expr), offset) => Ok(Some(ast::Limit { expr, offset })),
            (None, Some(off)) => {
                // OFFSET without LIMIT: use LIMIT -1 (unlimited) with the offset
                let unlimited =
                    Box::new(ast::Expr::Literal(ast::Literal::Numeric("-1".to_string())));
                Ok(Some(ast::Limit {
                    expr: unlimited,
                    offset: Some(off),
                }))
            }
            (None, None) => Ok(None),
        }
    }

    /// Non-negative integer literals are kept as written because the planner
    /// optimizes literal limits.
    fn translate_limit_value(
        &self,
        node: Option<NodeRef<'_>>,
        clause: &str,
        when_null: &str,
    ) -> Result<Option<Box<ast::Expr>>, ParseError> {
        let value = self.translate_expr(node)?;
        match &value {
            ast::Expr::Literal(ast::Literal::Null) => return Ok(None),
            ast::Expr::Literal(ast::Literal::Numeric(n))
                if n.parse::<i64>().is_ok_and(|n| n >= 0) =>
            {
                return Ok(Some(Box::new(value)));
            }
            _ => {}
        }
        let value = ast::Expr::Cast {
            expr: Box::new(value),
            type_name: Some(ast::Type {
                namespace: None,
                name: "bigint".to_string(),
                size: None,
                array_dimensions: 0,
            }),
        };
        let checked_value = function_call(
            "pg_limit_value",
            vec![
                value,
                ast::Expr::Literal(ast::Literal::String(format!("'{clause}'"))),
            ],
        );
        let no_limit = ast::Expr::Literal(ast::Literal::Numeric(when_null.into()));
        Ok(Some(Box::new(function_call(
            "coalesce",
            vec![checked_value, no_limit],
        ))))
    }

    /// `only_target_in_scope` is false when the FROM clause of an UPDATE adds
    /// tables that RETURNING can name.
    fn translate_returning(
        &self,
        returning_clause: Option<View<'_, ReturningClause>>,
        target: View<'_, RangeVar>,
        only_target_in_scope: bool,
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
            if only_target_in_scope {
                if let Some(error) = star_qualified_by_other_table(node, target) {
                    return Err(error);
                }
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
                                Some(val),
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
                    Some(Box::new(self.translate_expr(Some(wc))?))
                } else {
                    None
                };

                ast::UpsertDo::Set { sets, where_clause }
            }
            other => {
                return Err(ParseError::sqlstate(
                    ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!("Unsupported ON CONFLICT action: {other:?}"),
                ))
            }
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
                            reject_index_elem_clauses(idx_elem, "an ON CONFLICT target")?;
                            if idx_elem.name().unwrap_or_default().is_empty() {
                                return Err(ParseError::not_supported(
                                    "an expression in an ON CONFLICT target",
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
                    Some(Box::new(self.translate_expr(Some(wc))?))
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
        val: Option<NodeRef<'_>>,
    ) -> Result<(), ParseError> {
        let Some(NodeRef::MultiAssignRef(multi_assign)) = val else {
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
        let expr = match Some(source) {
            Some(NodeRef::RowExpr(row)) => self.translate_row(row)?,
            Some(NodeRef::SubLink(_)) => self.translate_expr(Some(source))?,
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
            .map(|arg| self.translate_expr(arg).map(Box::new))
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
                        Box::new(self.translate_expr(Some(sort_node))?)
                    } else {
                        return Err(ParseError::internal_error(
                            "Missing sort expression".to_string(),
                        ));
                    };

                    let order = match sort_by.sortby_dir() {
                        pg_ast::SortByDir::SortbyAsc => Some(ast::SortOrder::Asc),
                        pg_ast::SortByDir::SortbyDesc => Some(ast::SortOrder::Desc),
                        pg_ast::SortByDir::SortbyUsing => {
                            let names = extract_key_columns(sort_by.use_op())?;
                            match unqualified_name(&names, is_pg_catalog).map(String::as_str) {
                                Some("<") => Some(ast::SortOrder::Asc),
                                Some(">") => Some(ast::SortOrder::Desc),
                                _ => {
                                    return Err(ParseError::not_supported(
                                        "ORDER BY ... USING operator",
                                    ))
                                }
                            }
                        }
                        _ => None, // Default or undefined
                    };

                    let nulls = Self::translate_nulls_order(sort_by.sortby_nulls(), order);
                    sorted_columns.push(ast::SortedColumn { expr, order, nulls });
                }
                _ => {
                    return Err(ParseError::sqlstate(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        format!("Unsupported ORDER BY clause item: {node:?}"),
                    ));
                }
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

    /// Where PostgreSQL puts the NULLs of an index column that names no NULL order.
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

        // Map PostgreSQL boolean operators to Turso operators
        match bool_expr.boolop() {
            BoolExprType::NotExpr => {
                // NOT is unary, handle differently
                if bool_expr.args().len() != 1 {
                    return Err(ParseError::internal_error(
                        "NOT expression must have exactly 1 argument".to_string(),
                    ));
                }
                let operand = Box::new(self.translate_operand(bool_expr.args().get(0).flatten())?);
                Ok(ast::Expr::Unary(ast::UnaryOperator::Not, operand))
            }
            BoolExprType::AndExpr => {
                if bool_expr.args().len() < 2 {
                    return Err(ParseError::internal_error(
                        "AND expression must have at least 2 arguments".to_string(),
                    ));
                }
                // Combine all arguments into a binary tree with AND
                let mut result = self.translate_operand(bool_expr.args().get(0).flatten())?;
                for arg in bool_expr.args().iter().skip(1) {
                    let right = self.translate_operand(arg)?;
                    result =
                        ast::Expr::Binary(Box::new(result), ast::Operator::And, Box::new(right));
                }
                Ok(result)
            }
            BoolExprType::OrExpr => {
                if bool_expr.args().len() < 2 {
                    return Err(ParseError::internal_error(
                        "OR expression must have at least 2 arguments".to_string(),
                    ));
                }
                // Combine all arguments into a binary tree with OR
                let mut result = self.translate_operand(bool_expr.args().get(0).flatten())?;
                for arg in bool_expr.args().iter().skip(1) {
                    let right = self.translate_operand(arg)?;
                    result =
                        ast::Expr::Binary(Box::new(result), ast::Operator::Or, Box::new(right));
                }
                Ok(result)
            }
        }
    }

    /// PostgreSQL's parse tree has no nodes for parentheses, so an operand that
    /// is itself an operator expression gets wrapped here. Without this the
    /// grouping is lost when the expression is written back as SQL, for example
    /// `(1+2)*3` in a DEFAULT stored in the table SQL would become `1 + 2 * 3`.
    fn translate_operand(&self, node: Option<NodeRef<'_>>) -> Result<ast::Expr, ParseError> {
        let expr = self.translate_expr(node)?;
        Ok(match expr {
            ast::Expr::Binary(..)
            | ast::Expr::Unary(..)
            | ast::Expr::Between { .. }
            | ast::Expr::Like { .. }
            | ast::Expr::IsNull(_)
            | ast::Expr::NotNull(_)
            | ast::Expr::InList { .. }
            | ast::Expr::InSelect { .. }
            | ast::Expr::InTable { .. } => ast::Expr::Parenthesized(vec![Box::new(expr)]),
            _ => expr,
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
            data_type: Some(options.data_type.ast_type()),
        })
    }

    fn translate_create_domain(
        &self,
        domain: View<'_, CreateDomainStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        use pg_ast::ConstrType;

        let domain_name = self.type_target_name(
            domain.domainname(),
            self.statement_target_location(),
            TypeResolution::Created,
        )?;

        // Extract base type from type_name and map PG type names to Turso names
        let type_name_node = domain
            .type_name()
            .ok_or_else(|| ParseError::internal_error("CREATE DOMAIN missing base type"))?;
        let pg_type = self.read_type_name(type_name_node)?.sql_name();
        if !type_name_node.typmods().is_empty() {
            let error =
                ParseError::not_supported(format!("a type modifier on {pg_type} in CREATE DOMAIN"));
            let error = if pg_type == "varchar" {
                error.with_hint("Use varchar with CHECK (length(VALUE) <= n). A cast of a longer value to the domain then fails instead of being cut to n characters.")
            } else {
                error
            };
            return Err(error);
        }
        if !type_name_node.array_bounds().is_empty() {
            return Err(ParseError::not_supported(
                "CREATE DOMAIN over an array type",
            ));
        }
        if domain
            .coll_clause()
            .is_some_and(|c| !is_binary_collation(c.collname()))
        {
            return Err(ParseError::not_supported(
                "a non-binary COLLATE in CREATE DOMAIN",
            ));
        }
        let base_type = match map_pg_type(&pg_type, &[]) {
            Some(mapping) => mapping.type_name,
            None => pg_type, // custom type or domain — pass through
        };

        // Process constraints
        let mut default = None;
        let mut not_null = false;
        let mut constraints = Vec::new();

        for constraint_node in domain.constraints() {
            let Some(NodeRef::Constraint(constraint)) = constraint_node else {
                return Err(ParseError::internal_error(
                    "CREATE DOMAIN: unexpected constraint node",
                ));
            };
            reject_constraint_attributes(constraint)?;
            let contype = constraint.contype();
            match contype {
                ConstrType::ConstrDefault => {
                    if default.is_some() {
                        return Err(ParseError::syntax_error("multiple default expressions"));
                    }
                    let raw_expr = constraint
                        .raw_expr()
                        .ok_or_else(|| ParseError::internal_error("DEFAULT missing expression"))?;
                    default = Some(Box::new(self.translate_expr(Some(raw_expr))?));
                }
                ConstrType::ConstrNotnull => {
                    not_null = true;
                }
                ConstrType::ConstrNull => {}
                ConstrType::ConstrCheck => {
                    if let Some(ref raw_expr) = constraint.raw_expr() {
                        let check_expr = self.translate_expr(Some(*raw_expr))?;
                        let name = if constraint.conname().unwrap_or_default().is_empty() {
                            None
                        } else {
                            Some(constraint.conname().unwrap_or_default().to_string())
                        };
                        constraints.push(ast::DomainConstraint {
                            name,
                            check: Box::new(check_expr),
                        });
                    } else {
                        return Err(ParseError::internal_error(
                            "CHECK constraint missing expression",
                        ));
                    }
                }
                other => {
                    return Err(ParseError::not_supported(format!(
                        "domain constraint {}",
                        constr_type_name(other)
                    )))
                }
            }
        }

        Ok(ast::Stmt::CreateDomain {
            if_not_exists: false,
            domain_name,
            base_type,
            default,
            not_null,
            constraints,
        })
    }
}

/// The name of the table and of the column of the call in FROM that replaces
/// a set-returning function of a select list. The parser cuts an identifier
/// of a statement to 63 bytes, so no statement can write this name.
const SELECT_LIST_FUNCTION: &str =
    "the set-returning function of the select list, which no statement names";
const _: () = assert!(SELECT_LIST_FUNCTION.len() > 63);

/// What a call of a function in FROM looks like, before its arguments are translated.
#[derive(Clone, Copy)]
struct CallSyntax {
    arg_count: usize,
    schema_qualified: bool,
    has_column_definition_list: bool,
}

/// A table function that PostgreSQL has in FROM and that is a call of a table function of
/// the engine here. The call is a SELECT over the engine's table function.
struct RewrittenFunction {
    name: &'static str,
    /// The name of the engine's table function, in the main schema.
    engine_name: &'static str,
    /// Refuses a call that PostgreSQL refuses for this function.
    check_call: fn(CallSyntax) -> Result<(), ParseError>,
    /// The column of the engine's table function that holds each column of the result,
    /// and the name PostgreSQL gives that column, for a call with this many arguments.
    columns: fn(usize) -> Vec<(ast::Expr, String)>,
}

fn is_cast_to_interval_or_time(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Cast {
            type_name: Some(ty),
            ..
        } => {
            ty.array_dimensions == 0
                && matches!(ty.name.to_ascii_lowercase().as_str(), "interval" | "time")
        }
        ast::Expr::Parenthesized(inner) => {
            inner.iter().any(|expr| is_cast_to_interval_or_time(expr))
        }
        _ => false,
    }
}

/// The most arrays one call of unnest() in FROM can take.
pub const MAX_UNNEST_ARRAYS: usize = 100;

/// The column of the unnest table function with the elements of its `array`th argument,
/// counted from 1.
pub fn unnest_column_name(array: usize) -> String {
    if array == 1 {
        "unnest".to_string()
    } else {
        format!("unnest{array}")
    }
}

fn rewritten_function(name: &str) -> Option<&'static RewrittenFunction> {
    REWRITTEN_FUNCTIONS
        .iter()
        .find(|function| function.name == name)
}

/// Table functions of the engine that go to a function in FROM unchanged, besides the
/// `pragma_*` functions. Any other function in FROM is refused, so a table function of
/// SQLite is not offered under a name PostgreSQL has.
const POSTGRES_TABLE_FUNCTIONS: [&str; 3] = [
    "pg_options_to_table",
    "pg_input_error_info",
    "pg_get_tabledef",
];

const REWRITTEN_FUNCTIONS: [RewrittenFunction; 3] = [
    RewrittenFunction {
        name: "unnest",
        engine_name: "unnest",
        check_call: |call| {
            let count = call.arg_count;
            if count == 0 || (call.schema_qualified && count > 1) {
                return Err(ParseError::sqlstate(
                    ERRCODE_UNDEFINED_FUNCTION,
                    if count == 0 {
                        "function unnest() does not exist".into()
                    } else {
                        format!("function unnest with {count} arguments does not exist")
                    },
                ));
            }
            if count > MAX_UNNEST_ARRAYS {
                return Err(ParseError::not_supported(format!(
                    "unnest() with more than {MAX_UNNEST_ARRAYS} arrays"
                )));
            }
            if count > 1 && call.has_column_definition_list {
                return Err(ParseError::syntax_error(
                    "UNNEST() with multiple arguments cannot have a column definition list",
                ));
            }
            Ok(())
        },
        columns: |count| {
            (1..=count)
                .map(|array| {
                    (
                        ast::Expr::Id(exact_name(unnest_column_name(array))),
                        "unnest".to_string(),
                    )
                })
                .collect()
        },
    },
    RewrittenFunction {
        name: "generate_series",
        engine_name: "generate_series",
        check_call: |call| {
            if !(2..=3).contains(&call.arg_count) {
                return Err(ParseError::sqlstate(
                    ERRCODE_UNDEFINED_FUNCTION,
                    format!(
                        "function generate_series with {} arguments does not exist",
                        call.arg_count
                    ),
                ));
            }
            Ok(())
        },
        columns: |_| vec![(ast::Expr::Id(exact_name("value")), "generate_series".into())],
    },
    RewrittenFunction {
        name: "json_each",
        engine_name: "pg_json_each",
        check_call: |call| {
            if call.arg_count != 1 {
                return Err(ParseError::sqlstate(
                    ERRCODE_UNDEFINED_FUNCTION,
                    format!(
                        "function json_each with {} arguments does not exist",
                        call.arg_count
                    ),
                ));
            }
            Ok(())
        },
        columns: |_| {
            let cast = |name: &str, type_name: &str| ast::Expr::Cast {
                expr: Box::new(ast::Expr::Id(exact_name(name))),
                type_name: Some(ast::Type {
                    namespace: None,
                    name: type_name.to_string(),
                    size: None,
                    array_dimensions: 0,
                }),
            };
            vec![
                (cast("key", "TEXT"), "key".to_string()),
                (ast::Expr::Id(exact_name("value")), "value".to_string()),
            ]
        },
    },
];

fn function_qualified_name(func_name: &str) -> ast::QualifiedName {
    let name = exact_name(func_name);
    if is_catalog_table_name(func_name) {
        ast::QualifiedName::fullname(exact_name("main"), name)
    } else {
        ast::QualifiedName::single(name)
    }
}

#[allow(clippy::vec_box)]
fn translate_rewritten_function(
    function: &RewrittenFunction,
    range_func: View<'_, RangeFunction>,
    args: Vec<Box<ast::Expr>>,
    call: CallSyntax,
) -> Result<ast::SelectTable, ParseError> {
    (function.check_call)(call)?;
    // FIXME(pg-catalog): The engine's generate_series reads an interval as a step
    // of 1 and never ends. A call is refused only when an argument is written as
    // an interval or a time: the types of a column or a function result are not
    // known here. Resolving the call by the pg_proc rows of generate_series replaces this.
    if function.name == "generate_series" && args.iter().any(|arg| is_cast_to_interval_or_time(arg))
    {
        return Err(ParseError::not_supported(
            "generate_series with an interval or time argument",
        ));
    }
    if call.has_column_definition_list {
        return Err(ParseError::syntax_error(
            "a column definition list is only allowed for functions returning \"record\"",
        ));
    }
    let (sources, mut default_names): (Vec<_>, Vec<_>) =
        (function.columns)(args.len()).into_iter().unzip();
    if let ([name], Some(table_alias)) = (default_names.as_mut_slice(), range_func.alias()) {
        table_alias.aliasname().unwrap_or_default().clone_into(name);
    }
    lateral_function_call(
        range_func,
        function.name,
        ast::QualifiedName::fullname(exact_name("main"), exact_name(function.engine_name)),
        args,
        sources,
        default_names,
    )
}

/// The function `name` in FROM, as a lateral SELECT from the table function
/// `module`. `sources` are the columns of the table function that hold the
/// columns of the result, and `default_names` are the names of the result
/// without a column alias list.
#[allow(clippy::vec_box)]
fn lateral_function_call(
    range_func: View<'_, RangeFunction>,
    name: &str,
    module: ast::QualifiedName,
    args: Vec<Box<ast::Expr>>,
    mut sources: Vec<ast::Expr>,
    default_names: Vec<String>,
) -> Result<ast::SelectTable, ParseError> {
    let names = range_function_column_names(range_func, default_names)?;
    if range_func.ordinality() {
        sources.push(row_number());
    }
    let columns = sources
        .into_iter()
        .zip(names)
        .map(|(source, name)| {
            ast::ResultColumn::Expr(Box::new(source), Some(ast::As::Elided(exact_name(name))))
        })
        .collect();
    let alias = range_func
        .alias()
        .map_or(name, |alias| alias.aliasname().unwrap_or_default());
    Ok(ast::SelectTable::Select {
        select: function_select(module, args, columns),
        alias: Some(ast::As::Elided(exact_name(alias))),
        lateral: true,
    })
}

/// The rows of `pg_proc` of the set-returning functions of pg_catalog that
/// are named `name`.
fn set_returning_functions(name: &str) -> &'static [&'static turso_pg_catalog::PgProc] {
    type Rows = std::collections::HashMap<&'static str, Vec<&'static turso_pg_catalog::PgProc>>;
    static ROWS: std::sync::LazyLock<Rows> = std::sync::LazyLock::new(|| {
        let mut rows = Rows::new();
        for row in &turso_pg_catalog::PG_PROC {
            if row.proretset && row.pronamespace == turso_pg_catalog::PG_CATALOG_NAMESPACE {
                rows.entry(row.proname).or_default().push(row);
            }
        }
        rows
    });
    ROWS.get(name).map_or(&[], Vec::as_slice)
}

/// The names that PostgreSQL gives the columns of the result of `function`:
/// the names of its OUT parameters, or its own name when it has none.
fn function_column_names(function: &turso_pg_catalog::PgProc) -> Vec<String> {
    let (Some(modes), Some(names)) = (function.proargmodes, function.proargnames) else {
        return vec![function.proname.to_string()];
    };
    modes
        .iter()
        .zip(names)
        .filter(|(mode, _)| matches!(mode, 'o' | 'b' | 't'))
        .map(|(_, name)| name.to_string())
        .collect()
}

/// A SELECT of `columns` from a call of the table function `function`.
#[allow(clippy::vec_box)]
fn function_select(
    function: ast::QualifiedName,
    args: Vec<Box<ast::Expr>>,
    columns: Vec<ast::ResultColumn>,
) -> ast::Select {
    ast::Select {
        with: None,
        body: ast::SelectBody {
            select: ast::OneSelect::Select {
                distinctness: None,
                columns,
                from: Some(ast::FromClause {
                    select: Box::new(ast::SelectTable::TableCall(function, args, None, None)),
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
    }
}

fn bigint(expr: ast::Expr) -> ast::Expr {
    ast::Expr::Cast {
        expr: Box::new(expr),
        type_name: Some(ast::Type {
            namespace: None,
            name: "BIGINT".to_string(),
            size: None,
            array_dimensions: 0,
        }),
    }
}

/// The number of a row of a function in FROM, counted from 1 for each call of the function.
fn row_number() -> ast::Expr {
    bigint(ast::Expr::FunctionCall {
        name: exact_name("row_number"),
        distinctness: None,
        args: vec![],
        order_by: vec![],
        within_group: vec![],
        filter_over: ast::FunctionTail {
            filter_clause: None,
            over_clause: Some(Box::new(ast::Over::Window(ast::Window {
                base: None,
                partition_by: vec![],
                order_by: vec![],
                frame_clause: None,
            }))),
        },
        schema_expr: Default::default(),
    })
}

/// The names of the columns of a function in FROM. `function_columns` are the
/// names without a column alias list. WITH ORDINALITY adds a last column.
fn range_function_column_names(
    range_func: View<'_, RangeFunction>,
    function_columns: Vec<String>,
) -> Result<Vec<String>, ParseError> {
    let mut names = function_columns;
    if range_func.ordinality() {
        // FIXME: PostgreSQL types this column bigint. It is reported as integer until
        // a subquery column reports the type of its expression.
        names.push("ordinality".to_string());
    }
    if let Some(alias) = range_func.alias() {
        let aliases = alias_column_names(alias)?;
        if aliases.len() > names.len() {
            return Err(ParseError::sqlstate(
                ERRCODE_INVALID_COLUMN_REFERENCE,
                format!(
                    "table \"{}\" has {} columns available but {} columns specified",
                    alias.aliasname().unwrap_or_default(),
                    names.len(),
                    aliases.len()
                ),
            ));
        }
        for (name, alias) in names.iter_mut().zip(aliases) {
            *name = alias;
        }
    }
    let has_two_columns_with_one_name = names.iter().enumerate().any(|(i, name)| {
        names[..i]
            .iter()
            .any(|earlier| earlier.eq_ignore_ascii_case(name))
    });
    if has_two_columns_with_one_name {
        return Err(ParseError::not_supported(
            "two columns with the same name in a function in FROM",
        ));
    }
    Ok(names)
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
    /// The type that the name of an integer type, in the lowercase spelling
    /// of PostgreSQL, stands for.
    fn of_name(name: &str) -> Option<Self> {
        match name {
            "int2" | "smallint" => Some(Self::Smallint),
            "int4" | "integer" | "int" => Some(Self::Integer),
            "int8" | "bigint" => Some(Self::Bigint),
            _ => None,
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

    /// The type as the statement that makes the sequence names it.
    fn ast_type(self) -> ast::Type {
        ast::Type {
            namespace: None,
            name: match self {
                Self::Smallint => "int2",
                Self::Integer => "int4",
                Self::Bigint => "int8",
            }
            .to_string(),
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
        let declared = match (as_type_name, data_type) {
            (Some(type_name), _) => Some(sequence_data_type(type_name)?),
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
            start,
            increment,
            min_value,
            max_value,
            cycle,
        })
    }
}

/// The integer type that `AS type` of a sequence names.
fn sequence_data_type(type_name: View<'_, TypeName>) -> Result<SequenceDataType, ParseError> {
    let names = extract_key_columns(type_name.names())?;
    let name = object_name(type_name.names(), is_default_schema, "type")?;
    if names.len() == 2 && !is_pg_catalog(&names[0]) {
        return Err(type_does_not_exist(&names.join(".")));
    }
    if name.chars().any(char::is_uppercase) {
        return Err(type_does_not_exist(&name));
    }
    let integer_type = SequenceDataType::of_name(name.as_str()).ok_or_else(|| {
        ParseError::sqlstate(
            ERRCODE_INVALID_PARAMETER_VALUE,
            "sequence type must be smallint, integer, or bigint".to_string(),
        )
    })?;
    // PostgreSQL refuses a modifier on an integer type as a syntax error.
    // The grammar gives a sequence type no array bounds.
    if !type_name.typmods().is_empty() || !type_name.array_bounds().is_empty() {
        return Err(ParseError::syntax_error(format!(
            "CREATE SEQUENCE AS {name} with a modifier is not supported"
        )));
    }
    Ok(integer_type)
}

fn type_does_not_exist(name: &str) -> ParseError {
    ParseError::sqlstate(
        ERRCODE_UNDEFINED_OBJECT,
        format!("type \"{name}\" does not exist"),
    )
}

/// The sequence name an identity column's `SEQUENCE NAME` option gives, if
/// any, and the identity options without it. The name has to be in the
/// table's schema.
fn identity_sequence_name<'a>(
    options: ListRef<'a>,
    tbl_name: &ast::QualifiedName,
) -> Result<(Option<String>, Vec<Option<NodeRef<'a>>>), ParseError> {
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
        let name = match parts.as_slice() {
            [name] => *name,
            [schema, name] if *schema == serial_sequence_namespace(tbl_name) => *name,
            _ => {
                return Err(ParseError::not_supported(
                    "SEQUENCE NAME in a schema other than the table's",
                ))
            }
        };
        if sequence_name.replace(name.to_string()).is_some() {
            return Err(ParseError::conflicting_options());
        }
    }
    Ok((sequence_name, rest))
}

/// `<table>_<column>_seq`, the name PostgreSQL gives the sequence of a serial
/// or identity column when nothing else has it.
fn default_serial_sequence_name(tbl_name: &ast::QualifiedName, column: &str) -> String {
    format!("{}_{}_seq", tbl_name.name.as_str(), column)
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
fn bare_table_name(name: &str) -> &str {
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
            | "pg_input_error_info"
            | "pg_options_to_table"
            | "unnest"
            | "pg_get_tabledef"
            | "pg_settings"
            | "pg_extension"
            | "pg_depend"
            | "pg_tablespace"
            | "pg_init_privs"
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

/// Whether `name` is a table or view of pg_catalog: a catalog table name
/// that is not a table function. `name` is compared as PostgreSQL compares
/// names, with its case, so the quoted name "PG_CLASS" is not pg_class.
///
/// FIXME(pg-catalog): This hand-codes which names are relations of
/// pg_catalog, from the names that a FROM clause reads from the main
/// database. A lookup of the name in pg_class, in the pg_catalog
/// namespace, would replace it.
pub fn is_catalog_relation_name(name: &str) -> bool {
    // Every catalog name is in lowercase.
    !name.bytes().any(|byte| byte.is_ascii_uppercase())
        && is_catalog_table_name(name)
        && !POSTGRES_TABLE_FUNCTIONS.contains(&name)
        && rewritten_function(name).is_none()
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

/// The error of PostgreSQL for `qualifier.*` that cannot name the target,
/// when the target is the only table in scope. None when the node is not
/// such a star, or when only the schema that the target resolves to decides
/// it, which the translator does not know.
fn star_qualified_by_other_table(
    node: Option<NodeRef<'_>>,
    target: View<'_, RangeVar>,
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

/// The error of PostgreSQL's `checkWellFormedRecursion` for CTE `cte` of a
/// WITH RECURSIVE, without the checks of the arms of the UNION. None when the
/// query of the CTE is not a SELECT, does not refer to the CTE or has the form
/// that PostgreSQL accepts. For a query that refers to the CTE, the engine
/// would run ORDER BY as the order of the recursion queue and LIMIT and OFFSET
/// as stops of the recursion, as SQLite does.
fn recursive_cte_error(cte: View<'_, CommonTableExpr>) -> Option<ParseError> {
    let query = cte.ctequery()?;
    let NodeRef::SelectStmt(select) = query else {
        return None;
    };
    if !refers_to_cte(query, cte.ctename().unwrap_or_default()) {
        return None;
    }
    if select.op() != pg_ast::SetOperation::SetopUnion {
        return Some(ParseError::sqlstate(ERRCODE_INVALID_RECURSION, format!(
                "recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term",
                cte.ctename().unwrap_or_default()
            )));
    }
    // LIMIT ALL, LIMIT NULL and OFFSET NULL count too: the parse tree has
    // them as a NULL constant.
    let clause = if !select.sort_clause().is_empty() {
        "ORDER BY"
    } else if select.limit_offset().is_some() {
        "OFFSET"
    } else if select.limit_count().is_some() {
        "LIMIT"
    } else if !select.locking_clause().is_empty() {
        "FOR UPDATE/SHARE"
    } else {
        return None;
    };
    Some(ParseError::sqlstate(
        ERRCODE_FEATURE_NOT_SUPPORTED,
        format!("{clause} in a recursive query is not implemented"),
    ))
}

/// Whether `query` names the CTE `cte_name` as an unqualified table, outside
/// the part of `query` where a WITH inside it gives the name to a CTE of its
/// own. A WITH RECURSIVE gives the name to all of its CTEs and its main query;
/// a WITH gives it to the CTEs after that CTE and to its main query.
fn refers_to_cte(query: NodeRef<'_>, cte_name: &str) -> bool {
    // A node is found again by its location in the query text.
    let references = |node: NodeRef<'_>| -> Vec<i32> {
        node.descendants()
            .filter_map(|node| match node {
                NodeRef::RangeVar(table)
                    if table.schemaname().unwrap_or_default().is_empty()
                        && table.relname().unwrap_or_default() == cte_name =>
                {
                    Some(table.location())
                }
                _ => None,
            })
            .collect()
    };
    let mut shadowed = std::collections::HashSet::new();
    for node in query.descendants() {
        let NodeRef::SelectStmt(select) = node else {
            continue;
        };
        let Some(with) = select.with_clause() else {
            continue;
        };
        let Some(position) = with.ctes().iter().position(|cte| {
            matches!(cte, Some(NodeRef::CommonTableExpr(cte)) if cte.ctename().unwrap_or_default() == cte_name)
        }) else {
            continue;
        };
        let outer_ctes = if with.recursive() { 0 } else { position + 1 };
        let outer: Vec<i32> = with
            .ctes()
            .iter()
            .take(outer_ctes)
            .flatten()
            .flat_map(&references)
            .collect();
        shadowed.extend(
            references(node)
                .into_iter()
                .filter(|location| !outer.contains(location)),
        );
    }
    references(query)
        .iter()
        .any(|location| !shadowed.contains(location))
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

/// Result of mapping a PostgreSQL type: the Turso type name, array dimensions,
/// and type parameters (e.g. `[4]` for `varchar(4)`, `[10, 2]` for `numeric(10, 2)`).
#[derive(Debug, Clone, PartialEq)]
pub struct PgTypeMapping {
    type_name: String,
    array_dimensions: u32,
    type_params: Vec<i64>,
}

impl PgTypeMapping {
    fn scalar(name: impl Into<String>) -> Self {
        Self {
            type_name: name.into(),
            array_dimensions: 0,
            type_params: vec![],
        }
    }

    fn with_params(name: impl Into<String>, params: Vec<i64>) -> Self {
        Self {
            type_name: name.into(),
            array_dimensions: 0,
            type_params: params,
        }
    }

    pub fn array(name: impl Into<String>, dims: u32) -> Self {
        Self {
            type_name: name.into(),
            array_dimensions: dims,
            type_params: vec![],
        }
    }
}

/// PostgreSQL to Turso type mapping.
/// Returns Turso custom type names (e.g. "boolean", "varchar(100)") when a
/// Returns true if the given PG type name is a serial variant (auto-incrementing integer).
/// Covers all PostgreSQL serial aliases: serial, serial2, serial4, serial8,
/// smallserial, bigserial.
fn is_serial_type(pg_type: &str) -> bool {
    matches!(
        pg_type.to_uppercase().as_str(),
        "SERIAL" | "SERIAL2" | "SERIAL4" | "SERIAL8" | "SMALLSERIAL" | "BIGSERIAL"
    )
}

/// built-in Turso type exists, otherwise returns the base SQLite type.
/// For array types (e.g. `INTEGER[]`, `_int4`), returns the base scalar type
/// with `array_dimensions > 0` so native Turso arrays are used.
// FIXME(pg-catalog): This maps PostgreSQL type names to Turso or SQLite type names by hand. A pg_type lookup replaces this.
fn map_pg_type(pg_type: &str, params: &[i64]) -> Option<PgTypeMapping> {
    // Check for array types first
    if pg_type.ends_with("[]") || (pg_type.starts_with('_') && !is_mangled_name(pg_type)) {
        let (base, dims) = if pg_type.ends_with("[]") {
            // Count and strip all trailing [] (handles text[][] etc.)
            let trimmed = pg_type.trim_end_matches("[]");
            let dims = (pg_type.len() - trimmed.len()) / 2;
            (trimmed, dims as u32)
        } else {
            // Strip leading _ (PG internal array notation) → 1 dimension
            (&pg_type[1..], 1u32)
        };
        // Recursively map the base type as a scalar
        let scalar = map_pg_type(base, params)?;
        return Some(PgTypeMapping {
            type_name: scalar.type_name,
            array_dimensions: scalar.array_dimensions + dims,
            type_params: scalar.type_params,
        });
    }

    let type_name = match pg_type.to_uppercase().as_str() {
        // Types with Turso custom type equivalents
        "BOOLEAN" | "BOOL" => "boolean".into(),
        "SMALLINT" | "INT2" => "smallint".into(),
        "BIGINT" | "INT8" => "bigint".into(),
        "UUID" => "uuid".into(),
        "CHAR" => "char".into(),
        "DATE" => "date".into(),
        "TIME" => "time".into(),
        "TIMESTAMP" => "timestamp".into(),
        "TIMESTAMPTZ" => "timestamptz".into(),
        "BYTEA" => "bytea".into(),
        "INET" => "inet".into(),
        "JSON" => "json".into(),
        "JSONB" => "jsonb".into(),

        // Parametric types — return base name + params separately
        "VARCHAR" | "BPCHAR" => {
            let name = if pg_type.eq_ignore_ascii_case("varchar") {
                "varchar"
            } else {
                "bpchar"
            };
            return match params.first() {
                Some(_) => Some(PgTypeMapping::with_params(name, params.to_vec())),
                None => Some(PgTypeMapping::scalar(name)),
            };
        }
        "NUMERIC" | "DECIMAL" => {
            return match params {
                [p, s] => Some(PgTypeMapping::with_params("numeric", vec![*p, *s])),
                [p] => Some(PgTypeMapping::with_params("numeric", vec![*p, 0])),
                _ => Some(PgTypeMapping::scalar("numeric")),
            };
        }

        "INTEGER" | "INT" | "INT4" | "SERIAL" | "SERIAL4" => "int4".into(),
        "BIGSERIAL" | "SERIAL8" => "bigint".into(),
        "SMALLSERIAL" | "SERIAL2" => "smallint".into(),

        // Base types (no Turso custom type needed)
        "REAL" | "FLOAT4" => "float4".into(),
        "DOUBLE PRECISION" | "FLOAT8" => "float8".into(),
        "TEXT" => "TEXT".into(),
        "BLOB" => "BLOB".into(),

        // Network types → custom types for proper PG wire OIDs
        "CIDR" => "cidr".into(),
        "MACADDR" => "macaddr".into(),
        "MACADDR8" => "macaddr8".into(),
        // tursopg has no type of its own for these, and a column stored as
        // another type would have the wrong type.
        "POINT" | "LINE" | "LSEG" | "BOX" | "PATH" | "POLYGON" | "CIRCLE" | "XML" | "TSVECTOR"
        | "TSQUERY" | "MONEY" | "BIT" | "VARBIT" => return None,
        "OID" => "oid".into(),
        "NAME" => "name".into(),
        "REGCLASS" => "regclass".into(),
        "REGTYPE" => "regtype".into(),
        "REGPROC" | "REGPROCEDURE" | "REGOPER" | "REGOPERATOR" | "REGCONFIG" | "REGDICTIONARY"
        | "REGNAMESPACE" | "REGROLE" => return None,

        // Unknown types pass through as-is (e.g. user-defined enums).
        // The custom type system will validate at CREATE TABLE time.
        _ => pg_type.to_lowercase(),
    };

    Some(PgTypeMapping {
        type_name,
        array_dimensions: 0,
        type_params: vec![],
    })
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

/// The trigger function that a test build of tursopg runs without PL/pgSQL.
/// A trigger stores each of its assignments as the command
/// `SELECT test_assign('column', value)`.
#[cfg(feature = "test_assign")]
pub const TEST_ASSIGN_FUNCTION: &str = "test_assign";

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

impl PostgreSQLTranslator {
    /// Translate `CREATE TYPE <name> AS ENUM (...)` to a Turso `CREATE TYPE ... AS
    /// ENUM`, which keeps the labels in the order they are given.
    fn translate_create_enum(
        &self,
        enum_stmt: View<'_, CreateEnumStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        let type_name = self.type_target_name(
            enum_stmt.type_name(),
            self.statement_target_location(),
            TypeResolution::Created,
        )?;

        // check_enum_labels checks the labels once the type's name is known to be
        // free, as PostgreSQL does.
        let mut labels = Vec::with_capacity(enum_stmt.vals().len());
        for val_node in enum_stmt.vals() {
            let Some(NodeRef::String(s)) = val_node else {
                return Err(ParseError::internal_error(
                    "ENUM label must be a string literal",
                ));
            };
            labels.push(ast::EnumLabel {
                label: s.sval().to_string(),
                id: None,
            });
        }

        Ok(ast::Stmt::CreateType {
            if_not_exists: false,
            type_name,
            body: ast::CreateTypeBody::Enum {
                labels,
                identity: None,
            },
        })
    }
}

/// The reason that `sql`, which is `ALTER TYPE ... ADD VALUE` or `ALTER TYPE
/// ... RENAME VALUE`, cannot be run, when its parse tree cannot tell what it
/// says: the parse tree holds no difference between an empty label and none,
/// so `RENAME VALUE '' TO 'x'` is the one of `ADD VALUE 'x'`, and so is `ADD
/// VALUE 'x' BEFORE ''`. `has_position` says whether the parse tree has a
/// label that the new one goes before or after.
pub fn unsupported_alter_enum(sql: &str, has_position: bool) -> Option<&'static str> {
    use pg_grammar_tables::active::tok;
    let scan = crate::scan(sql).ok()?;
    let tokens = scan.tokens();
    if tokens
        .windows(2)
        .any(|pair| pair[0].code == tok::RENAME && pair[1].code == tok::VALUE_P)
    {
        return Some("ALTER TYPE ... RENAME VALUE of an empty label is not supported");
    }
    let is_string = |code| code == tok::SCONST || code == tok::USCONST;
    if !has_position
        && tokens.windows(2).any(|pair| {
            (pair[0].code == tok::BEFORE || pair[0].code == tok::AFTER) && is_string(pair[1].code)
        })
    {
        return Some("ALTER TYPE ... ADD VALUE next to an empty label is not supported");
    }
    None
}

impl PostgreSQLTranslator {
    /// Translate `ALTER TYPE <name> ADD VALUE ...` and `ALTER TYPE <name> RENAME
    /// VALUE ... TO ...`.
    fn translate_alter_enum(
        &self,
        alter: View<'_, AlterEnumStmt>,
    ) -> Result<ast::Stmt, ParseError> {
        let type_name = self.type_target_name(
            alter.type_name(),
            self.statement_target_location(),
            TypeResolution::Existing,
        )?;
        let check_label = |label: &str| {
            if label.len() > MAX_IDENTIFIER_BYTES {
                return Err(ParseError::sqlstate(
                    ERRCODE_INVALID_NAME,
                    format!("invalid enum label \"{label}\""),
                ));
            }
            Ok(())
        };
        check_label(alter.new_val().unwrap_or_default())?;
        let body = if alter.old_val().unwrap_or_default().is_empty() {
            let position = if alter.new_val_neighbor().unwrap_or_default().is_empty() {
                None
            } else if alter.new_val_is_after() {
                Some(ast::EnumPosition::After(
                    alter.new_val_neighbor().unwrap_or_default().to_string(),
                ))
            } else {
                Some(ast::EnumPosition::Before(
                    alter.new_val_neighbor().unwrap_or_default().to_string(),
                ))
            };
            ast::AlterTypeBody::AddValue {
                label: alter.new_val().unwrap_or_default().to_string(),
                if_not_exists: alter.skip_if_new_val_exists(),
                position,
            }
        } else {
            ast::AlterTypeBody::RenameValue {
                from: alter.old_val().unwrap_or_default().to_string(),
                to: alter.new_val().unwrap_or_default().to_string(),
            }
        };
        Ok(ast::Stmt::AlterType { type_name, body })
    }
}

#[allow(clippy::vec_box)]
fn json_type(args: Vec<Box<ast::Expr>>) -> ast::Expr {
    ast::Expr::FunctionCall {
        name: exact_name("json_type"),
        distinctness: None,
        args,
        order_by: vec![],
        within_group: vec![],
        filter_over: ast::FunctionTail {
            filter_clause: None,
            over_clause: None,
        },
        schema_expr: Default::default(),
    }
}

fn json_type_or_raise(
    json_type: ast::Expr,
    value: ast::Expr,
    expected_type: &str,
    other_type_errors: &[(&str, String)],
    error: &str,
) -> ast::Expr {
    let string = |text: &str| {
        Box::new(ast::Expr::Literal(ast::Literal::String(format!(
            "'{text}'"
        ))))
    };
    let raise = |message: &str| {
        Box::new(ast::Expr::Raise(
            ast::ResolveType::Abort,
            Some(string(message)),
        ))
    };
    let expected_type = string(expected_type);
    ast::Expr::Case {
        base: Some(Box::new(ast::Expr::FunctionCall {
            name: exact_name("coalesce"),
            distinctness: None,
            args: vec![Box::new(json_type), expected_type.clone()],
            order_by: vec![],
            within_group: vec![],
            filter_over: ast::FunctionTail {
                filter_clause: None,
                over_clause: None,
            },
            schema_expr: Default::default(),
        })),
        when_then_pairs: std::iter::once((expected_type, Box::new(value)))
            .chain(
                other_type_errors
                    .iter()
                    .map(|(json_type, message)| (string(json_type), raise(message))),
            )
            .collect(),
        else_expr: Some(raise(error)),
    }
}

/// FIXME(pg-catalog): This finds a cast to int8 by its type name and checks a numeric literal in the parser because there is no typed expression tree. The pg_cast entry from numeric to bigint (function int8(numeric)), applied to a literal typed numeric, replaces this.
/// The operand of an int8 cast, made to raise "bigint out of range" when it is
/// a numeric literal outside the bigint range, where `CAST(x AS INTEGER)` would
/// clamp it. The literal is checked from its text, because a literal just past
/// the range becomes a REAL equal to i64::MIN or 2^63.
fn int8_cast_operand(arg: Option<NodeRef<'_>>, operand: ast::Expr) -> ast::Expr {
    match numeric_literal_text(arg) {
        Some(literal) if numeric_literal_exceeds_int8(literal) => {
            function_call("int8_out_of_range", vec![])
        }
        Some(literal) if numeric_literal_rounds_to_int8_max(literal) => {
            ast::Expr::Literal(ast::Literal::Numeric(i64::MAX.to_string()))
        }
        _ => operand,
    }
}

/// A literal that is in range but reads as the REAL 2^63, such as 9223372036854775807.4.
fn numeric_literal_rounds_to_int8_max(literal: &str) -> bool {
    literal
        .replace('_', "")
        .parse::<f64>()
        .is_ok_and(|value| value == 9223372036854775808.0)
}

/// The text of a non-integer numeric literal, also when written with a unary
/// plus. PostgreSQL's parser already folds a unary minus into the literal.
fn numeric_literal_text(arg: Option<NodeRef<'_>>) -> Option<&str> {
    use pg_ast::AExprKind;
    match arg? {
        NodeRef::AConst(constant) => match constant.val() {
            Some(Val::Fval(f)) => Some(f),
            _ => None,
        },
        NodeRef::AExpr(a_expr)
            if a_expr.kind() == AExprKind::AexprOp
                && a_expr.lexpr().is_none()
                && a_expr.name().len() == 1
                && matches!(
                    a_expr.name().first(),
                    Some(Some(NodeRef::String(name))) if name.sval() == "+"
                ) =>
        {
            numeric_literal_text(a_expr.rexpr())
        }
        _ => None,
    }
}

/// Rounds half away from zero before the range check, like PostgreSQL's
/// numeric to int8 cast.
fn numeric_literal_exceeds_int8(literal: &str) -> bool {
    let literal = literal.replace('_', "");
    let (negative, unsigned) = match literal.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, literal.as_str()),
    };
    let limit = if negative {
        i64::MIN.unsigned_abs() as u128
    } else {
        i64::MAX as u128
    };
    let radix = match unsigned.get(..2) {
        Some("0x" | "0X") => Some(16),
        Some("0o" | "0O") => Some(8),
        Some("0b" | "0B") => Some(2),
        _ => None,
    };
    if let Some(radix) = radix {
        let digits = unsigned[2..].trim_start_matches('0');
        // Too many digits for a u128 is far outside the bigint range.
        return u128::from_str_radix(digits, radix).map_or(!digits.is_empty(), |m| m > limit);
    }
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => match exponent.parse::<i64>() {
            Ok(exponent) => (mantissa, exponent),
            Err(_) => return false,
        },
        None => (unsigned, 0),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if !int_part
        .bytes()
        .chain(frac_part.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let all_digits = format!("{int_part}{frac_part}");
    let digits = all_digits.trim_start_matches('0').as_bytes();
    if digits.is_empty() {
        return false;
    }
    let int_len = (digits.len() as i64)
        .saturating_sub(frac_part.len() as i64)
        .saturating_add(exponent);
    if int_len > 19 {
        return true;
    }
    if int_len < 0 {
        return false;
    }
    let int_len = int_len as usize;
    let mut magnitude: u128 = 0;
    for i in 0..int_len {
        let digit = digits.get(i).map_or(0, |d| d - b'0');
        magnitude = magnitude * 10 + digit as u128;
    }
    if digits.get(int_len).is_some_and(|&d| d >= b'5') {
        magnitude += 1;
    }
    magnitude > limit
}

/// Whether `text` is digits with at most one decimal point, with or
/// without a sign before them, and then at most an exponent of three
/// digits. The type numeric accepts each such number: its largest value has
/// more than 100000 digits. The PostgreSQL parser puts the minus sign of a
/// negative number into the text of the constant.
fn is_decimal_number(text: &str) -> bool {
    let text = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (text, None),
    };
    let digits = mantissa.replacen('.', "", 1);
    let exponent_fits = exponent.is_none_or(|exponent| {
        let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        (1..=3).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit())
    });
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) && exponent_fits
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

/// Extract integer type modifiers from a column definition.
/// For `varchar(50)` this returns `[50]`, for `numeric(10, 2)` returns `[10, 2]`.
fn extract_integer_typmods(col_def: View<'_, ColumnDef>) -> Result<Vec<i64>, ParseError> {
    match col_def.type_name() {
        Some(type_name) => type_name_integer_typmods(type_name),
        None => Ok(vec![]),
    }
}

/// The integer type modifiers written after a type name, such as `[10, 2]`
/// for `numeric(10, 2)`.
fn type_name_integer_typmods(type_name: View<'_, TypeName>) -> Result<Vec<i64>, ParseError> {
    use pg_ast::view::a_const::Val;

    type_name
        .typmods()
        .iter()
        .map(|node| match node {
            Some(NodeRef::Integer(i)) => Ok(i.ival() as i64),
            Some(NodeRef::AConst(a_const)) => match a_const.val() {
                Some(Val::Ival(i)) => Ok(i as i64),
                _ => Err(ParseError::not_supported("non-integer type modifier")),
            },
            _ => Err(ParseError::not_supported("non-integer type modifier")),
        })
        .collect()
}

/// The size that a type is written with: `varchar(5)` is `(5)` and
/// `numeric(10)` is `(10, 0)`, as a column of the type has it.
fn type_size_of_modifiers(modifiers: &[i64]) -> Option<ast::TypeSize> {
    let number = |value: i64| {
        let literal = ast::Expr::Literal(ast::Literal::Numeric(value.unsigned_abs().to_string()));
        Box::new(if value < 0 {
            ast::Expr::Unary(ast::UnaryOperator::Negative, Box::new(literal))
        } else {
            literal
        })
    };
    match modifiers {
        [] => None,
        [length] => Some(ast::TypeSize::MaxSize(number(*length))),
        [precision, scale, ..] => Some(ast::TypeSize::TypeSize(number(*precision), number(*scale))),
    }
}

/// Fails when a run of subscripts, with no field name between, has more than
/// [ast::MAX_ARRAY_VALUE_DIMENSIONS] of them, as PostgreSQL does.
fn check_array_subscripts(indirection: ListRef<'_>) -> Result<(), ParseError> {
    let mut run = 0;
    for step in indirection.iter().chain([None]) {
        if matches!(step, Some(NodeRef::AIndices(_))) {
            run += 1;
            continue;
        }
        if run > ast::MAX_ARRAY_VALUE_DIMENSIONS {
            return Err(ParseError::sqlstate(
                ERRCODE_PROGRAM_LIMIT_EXCEEDED,
                format!(
                    "number of array dimensions ({run}) exceeds the maximum allowed ({})",
                    ast::MAX_ARRAY_VALUE_DIMENSIONS
                ),
            ));
        }
        run = 0;
    }
    Ok(())
}

/// PostgreSQL accepts any number of `[]` in a type name, but a Turso column
/// or cast holds at most [ast::MAX_ARRAY_DIMENSIONS].
fn check_array_dimensions(dimensions: u32) -> Result<(), ParseError> {
    if dimensions > ast::MAX_ARRAY_DIMENSIONS {
        return Err(ParseError::not_supported(format!(
            "an array type with {dimensions} dimensions (at most {})",
            ast::MAX_ARRAY_DIMENSIONS
        )));
    }
    Ok(())
}

/// Check the generated columns among `table_elts`, which declares every column of the table
/// when `has_all_columns` is set, in a table that already has `existing_generated_columns`.
/// `is_scalar_function` is the translator's check of `f(*)`.
fn validate_generated_columns<'a>(
    table_elts: impl IntoIterator<Item = Option<NodeRef<'a>>> + Copy,
    relation: View<'a, RangeVar>,
    has_all_columns: bool,
    existing_generated_columns: &'a [String],
    is_scalar_function: Option<&'a dyn Fn(&str) -> bool>,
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
        is_scalar_function,
    };
    let mut table_foreign_keys = Vec::new();
    for elt in table_elts {
        match elt {
            Some(NodeRef::ColumnDef(col)) => {
                table
                    .columns
                    .push((col.colname().unwrap_or_default(), col.type_name()));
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
    columns: Vec<(&'a str, Option<View<'a, TypeName>>)>,
    has_all_columns: bool,
    generated_columns: Vec<&'a str>,
    /// Whether a function called with `*` is neither an aggregate nor a
    /// window function; `None` when the translator does not check that.
    is_scalar_function: Option<&'a dyn Fn(&str) -> bool>,
}

impl GenerationTable<'_> {
    fn column_type(&self, name: &str) -> Result<ExprType, ParseError> {
        self.columns
            .iter()
            .find(|(column, _)| *column == name)
            .and_then(|(_, type_name)| ExprType::from_type_name(*type_name))
            .ok_or_else(undetermined_type)
    }
}

fn undetermined_type() -> ParseError {
    ParseError::sqlstate(
        ERRCODE_FEATURE_NOT_SUPPORTED,
        "cannot determine the type of an expression in a column generation expression".to_string(),
    )
}

/// Check that a generation expression is immutable and reads only the non-generated columns
/// of the row.
fn validate_generation_expression(
    expr: Option<NodeRef<'_>>,
    table: &GenerationTable<'_>,
) -> Result<(), ParseError> {
    let error = |sqlstate: &'static str, message: String| ParseError::sqlstate(sqlstate, message);
    let not_immutable = || {
        error(
            ERRCODE_INVALID_OBJECT_DEFINITION,
            "generation expression is not immutable".to_string(),
        )
    };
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
            NodeRef::FuncCall(call) => {
                let name = last_string(call.funcname())
                    .unwrap_or_default()
                    .to_lowercase();
                // PostgreSQL rejects `f(*)` on a function that is not an aggregate
                // before the checks below.
                if call.agg_star()
                    && table
                        .is_scalar_function
                        .is_some_and(|is_scalar| is_scalar(&name))
                {
                    return Err(star_argument_error(call.funcname()));
                }
                if call.over().is_some() {
                    return Err(error(
                        ERRCODE_WINDOWING_ERROR,
                        "window functions are not allowed in column generation expressions"
                            .to_string(),
                    ));
                }
                if is_aggregate_call(call) {
                    return Err(error(
                        ERRCODE_GROUPING_ERROR,
                        "aggregate functions are not allowed in column generation expressions"
                            .to_string(),
                    ));
                }
                if pg_func(&name).is_some_and(|f| f.set_returning) {
                    return Err(error(
                        ERRCODE_FEATURE_NOT_SUPPORTED,
                        "set-returning functions are not allowed in column generation expressions"
                            .to_string(),
                    ));
                }
                let is_tz_arg = |pos: usize| match call.args().get(pos) {
                    Some(arg) => Ok(matches!(
                        ExprType::of(arg, table)?,
                        ExprType::TimestampTz | ExprType::Literal
                    )),
                    None => Ok(false),
                };
                let immutability = immutability_of(&name);
                if !immutability.check(call.args().len(), is_tz_arg)? {
                    return Err(not_immutable());
                }
            }
            NodeRef::SqlvalueFunction(_) => return Err(not_immutable()),
            NodeRef::AExpr(operation) => {
                let operand_type = |operand: Option<NodeRef<'_>>| {
                    operand.map_or(Ok(ExprType::Other), |operand| {
                        ExprType::of(Some(operand), table)
                    })
                };
                let name = last_string(operation.name()).unwrap_or_default();
                if matches!(name.as_str(), "||" | "+" | "-")
                    && !operator_is_immutable(
                        &name,
                        operand_type(operation.lexpr())?,
                        operand_type(operation.rexpr())?,
                    )
                {
                    return Err(not_immutable());
                }
            }
            NodeRef::TypeCast(cast) => {
                let target =
                    ExprType::from_type_name(cast.type_name()).ok_or_else(undetermined_type)?;
                if target == ExprType::Text || target.is_datetime() {
                    let arg = cast.arg().ok_or_else(undetermined_type)?;
                    if !cast_is_immutable(ExprType::of(Some(arg), table)?, target) {
                        return Err(not_immutable());
                    }
                }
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
    if table.has_all_columns && !table.columns.iter().any(|(c, _)| *c == name) {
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

/// FIXME(pg-catalog): This hand-codes provolatile of the pg_proc functions behind pg_operator entries: timestamptz plus or minus interval is stable, and text || anynonarray is a stable SQL function that PostgreSQL inlines into a cast of the other operand to text, so it takes the volatility of that cast. It leaves out the comparisons of date and timestamp with timestamptz, which are stable: date with timestamptz does not compare at all, and core refuses timestamp with timestamptz in `refuse_timestamp_timestamptz_comparison_in_schema_expr`, because this translator checks only CREATE TABLE and has no column types for ALTER TABLE ADD COLUMN or CREATE INDEX. A lookup in pg_operator and pg_proc, with inlining of SQL functions, replaces this.
/// Whether operator `name` on operands of types `left` and `right` is immutable.
fn operator_is_immutable(name: &str, left: ExprType, right: ExprType) -> bool {
    use ExprType::*;
    match (name, left, right) {
        ("||", Text, other)
        | ("||", other, Text)
        | ("||", Literal, other)
        | ("||", other, Literal) => cast_is_immutable(other, Text),
        ("+", TimestampTz, Interval | Literal) | ("+", Interval | Literal, TimestampTz) => false,
        ("-", TimestampTz, Interval) => false,
        _ => true,
    }
}

/// FIXME(pg-catalog): This hand-codes the volatility of casts among date and time types, which is provolatile of the pg_cast function, and of casts between text and date and time types, which have no pg_cast entry and run the typinput or typoutput function of pg_type: all of them are stable except time_out and timetz_out. A lookup in pg_cast, pg_type and pg_proc replaces this.
/// Whether a cast from `source` to `target` is immutable.
fn cast_is_immutable(source: ExprType, target: ExprType) -> bool {
    use ExprType::*;
    match (source, target) {
        (Literal, _) => true,
        (Text, t) if t.is_datetime() => false,
        (Date | Timestamp | TimestampTz | Interval, Text) => false,
        (Date | Timestamp, TimestampTz) | (Time, TimeTz) => false,
        (TimestampTz, Date | Time | TimeTz | Timestamp) => false,
        _ => true,
    }
}

/// FIXME(pg-catalog): This is a small typed expression tree that knows only text and date and time types, built by hand for the volatility check. The typed expression tree of the binder replaces it.
/// The type of a value in a generation expression, as far as the volatility checks need it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExprType {
    Literal,
    Text,
    Date,
    Time,
    TimeTz,
    Timestamp,
    TimestampTz,
    Interval,
    Other,
}

impl ExprType {
    fn of(node: Option<NodeRef<'_>>, table: &GenerationTable<'_>) -> Result<Self, ParseError> {
        match node {
            Some(NodeRef::AConst(_)) => Ok(Self::Literal),
            Some(NodeRef::TypeCast(cast)) => {
                Self::from_type_name(cast.type_name()).ok_or_else(undetermined_type)
            }
            Some(NodeRef::ColumnRef(column)) => match column.fields().last().flatten() {
                Some(NodeRef::String(name)) => table.column_type(name.sval()),
                _ => Err(undetermined_type()),
            },
            Some(NodeRef::AExpr(operation)) => Self::of_operation(operation, table),
            Some(NodeRef::BoolExpr(_) | NodeRef::NullTest(_) | NodeRef::BooleanTest(_)) => {
                Ok(Self::Other)
            }
            _ => Err(undetermined_type()),
        }
    }

    fn of_operation(
        operation: View<'_, AExpr>,
        table: &GenerationTable<'_>,
    ) -> Result<Self, ParseError> {
        use pg_ast::AExprKind;
        let operand = |operand: Option<NodeRef<'_>>| {
            operand
                .map(|operand| Self::of(Some(operand), table))
                .transpose()
        };
        match operation.kind() {
            AExprKind::AexprOp => {
                let name = last_string(operation.name()).unwrap_or_default();
                Self::operator_result(
                    &name,
                    operand(operation.lexpr())?,
                    operand(operation.rexpr())?,
                )
                .ok_or_else(undetermined_type)
            }
            AExprKind::AexprNullif => operand(operation.lexpr())?.ok_or_else(undetermined_type),
            _ => Ok(Self::Other),
        }
    }

    /// FIXME(pg-catalog): This hand-codes the result types of the pg_operator entries for text and date and time operands. A lookup in a pg_operator table replaces this.
    /// The type an operator gives its result, for the operand types it has a rule for.
    fn operator_result(name: &str, left: Option<Self>, right: Option<Self>) -> Option<Self> {
        use ExprType::*;
        let instant = |t: ExprType| matches!(t, Timestamp | TimestampTz | Time | TimeTz);
        match (name, left, right) {
            ("=" | "<>" | "!=" | "<" | ">" | "<=" | ">=", Some(_), Some(_)) => Some(Other),
            ("+" | "-", None, Some(operand @ (Other | Interval))) => Some(operand),
            ("||", Some(Text), Some(_)) | ("||", Some(_), Some(Text)) => Some(Text),
            ("||", Some(Literal), Some(Literal)) => Some(Text),
            ("||", Some(Other), Some(Other)) => Some(Other),
            ("+" | "-" | "*" | "/" | "%" | "^", Some(Other | Literal), Some(Other | Literal)) => {
                Some(Other)
            }
            ("+" | "-", Some(t), Some(Interval | Literal)) if instant(t) => Some(t),
            ("+", Some(Interval), Some(t)) if instant(t) => Some(t),
            ("+" | "-", Some(Date), Some(Interval)) | ("+", Some(Interval), Some(Date)) => {
                Some(Timestamp)
            }
            ("+" | "-", Some(Interval), Some(Interval)) => Some(Interval),
            ("-", Some(Timestamp), Some(Timestamp))
            | ("-", Some(TimestampTz), Some(TimestampTz))
            | ("-", Some(Time), Some(Time)) => Some(Interval),
            ("-", Some(Date), Some(Date)) => Some(Other),
            ("+" | "-", Some(Date), Some(Other)) | ("+", Some(Other), Some(Date)) => Some(Date),
            ("*", Some(Interval), Some(Other | Literal))
            | ("*", Some(Other | Literal), Some(Interval))
            | ("/", Some(Interval), Some(Other | Literal)) => Some(Interval),
            _ => None,
        }
    }

    fn from_type_name(type_name: Option<View<'_, TypeName>>) -> Option<Self> {
        let name = last_string(type_name?.names())?;
        Some(match name.to_lowercase().as_str() {
            "text" | "varchar" | "bpchar" | "name" => Self::Text,
            "date" => Self::Date,
            "time" => Self::Time,
            "timetz" => Self::TimeTz,
            "timestamp" => Self::Timestamp,
            "timestamptz" => Self::TimestampTz,
            "interval" => Self::Interval,
            _ => Self::Other,
        })
    }

    fn is_datetime(self) -> bool {
        matches!(
            self,
            Self::Date
                | Self::Time
                | Self::TimeTz
                | Self::Timestamp
                | Self::TimestampTz
                | Self::Interval
        )
    }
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

/// Refuses a `CREATE TYPE ... AS ENUM` whose labels PostgreSQL's
/// EnumValuesCreate refuses: a label longer than 63 bytes, then a label given
/// twice, which breaks pg_enum's unique index on (enumtypid, enumlabel).
/// PostgreSQL creates the type before its labels, so a taken type name is
/// reported first; call this after the statement is prepared.
pub fn check_enum_labels(parse_result: &ParseResult) -> Result<(), ParseError> {
    let Some(NodeRef::CreateEnumStmt(enum_stmt)) = crate::first_statement(parse_result) else {
        return Ok(());
    };
    let labels: Vec<&str> = enum_stmt
        .vals()
        .iter()
        .filter_map(|val_node| match val_node {
            Some(NodeRef::String(s)) => Some(s.sval()),
            _ => None,
        })
        .collect();
    if let Some(label) = labels
        .iter()
        .find(|label| label.len() > MAX_IDENTIFIER_BYTES)
    {
        return Err(ParseError::sqlstate(
            ERRCODE_INVALID_NAME,
            format!("invalid enum label \"{label}\""),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    if !labels.iter().all(|label| seen.insert(label)) {
        return Err(ParseError::sqlstate(
            ERRCODE_UNIQUE_VIOLATION,
            "duplicate key value violates unique constraint \"pg_enum_typid_label_index\"",
        ));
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
/// has the name. Expressions are named like result columns, or `expr` when
/// they have no such name, and a column named twice gets a number after its
/// second use. None for other statements.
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

    let columns = column_names.join("_");
    let name = available_object_name(&table, Some(&columns), "idx", |name| {
        name_is_taken(schema, &table, name)
    })?;
    let on_location = crate::scan(sql)
        .expect("a statement that parses also scans")
        .tokens()
        .iter()
        .rfind(|token| {
            token.code == pg_grammar_tables::active::tok::ON
                && i64::from(token.start) < i64::from(relation.location())
        })
        .expect("CREATE INDEX has ON before its table")
        .start;
    Ok(Some((on_location as usize, name)))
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
    let Some(raw) = parse_result.statements().next() else {
        return Ok(None);
    };
    let Some(NodeRef::CreateSchemaStmt(cs)) = raw.stmt() else {
        return Ok(None);
    };
    if cs.authrole().is_some() {
        return Err(ParseError::not_supported("CREATE SCHEMA ... AUTHORIZATION"));
    }
    Ok(Some(PgCreateSchemaStmt {
        if_not_exists: cs.if_not_exists(),
        name: cs.schemaname().unwrap_or_default().to_string(),
        elements: create_schema_elements(
            raw,
            cs.schema_elts(),
            cs.schemaname().unwrap_or_default(),
        )?,
    }))
}

/// The SQL of each statement embedded in CREATE SCHEMA, like PostgreSQL's
/// transformCreateSchemaStmtElements(): an object named without a schema
/// goes to the new schema, an object named with another schema is an error,
/// and the statements run grouped by kind, so that a view can come before
/// the table it reads. The SQL of an element is its text in `raw`, from its
/// first token to the next element, with the schema written before the
/// name of an object that the text names without one.
fn create_schema_elements(
    raw: View<'_, pg_ast::RawStmt>,
    elements: ListRef<'_>,
    schema: &str,
) -> Result<Vec<String>, ParseError> {
    let tokens = crate::statement_tokens(raw)?;
    let starts = crate::element_starts(&tokens);
    if starts.len() != elements.len() {
        return Err(ParseError::internal_error(
            "CREATE SCHEMA: the elements are not where the text has them",
        ));
    }
    let source = raw.ast().source();
    let mut elements = elements
        .iter()
        .zip(0..)
        .map(|(element, k)| {
            let element = element.expect("CREATE SCHEMA elements are statements");
            let (order, relation) = match element {
                NodeRef::CreateSeqStmt(stmt) => (0, stmt.sequence()),
                NodeRef::CreateStmt(stmt) => (1, stmt.relation()),
                NodeRef::ViewStmt(stmt) => (2, stmt.view()),
                NodeRef::IndexStmt(stmt) => (3, stmt.relation()),
                NodeRef::CreateTrigStmt(stmt) => (4, stmt.relation()),
                NodeRef::GrantStmt(_) => (5, None),
                other => unreachable!("CREATE SCHEMA cannot contain {other:?}"),
            };
            let first = starts[k];
            let last = starts.get(k + 1).map_or(tokens.len(), |&next| next) - 1;
            let start = tokens[first].start as usize;
            let mut sql = source
                .get(start..tokens[last].end as usize)
                .ok_or_else(|| ParseError::internal_error("CREATE SCHEMA: no text for an element"))?
                .to_string();
            if let Some(relation) = relation {
                if relation.schemaname().unwrap_or_default().is_empty() {
                    let at = usize::try_from(relation.location())
                        .ok()
                        .and_then(|location| location.checked_sub(start))
                        .filter(|&at| sql.is_char_boundary(at))
                        .ok_or_else(|| {
                            ParseError::internal_error("CREATE SCHEMA: no name in an element")
                        })?;
                    sql.insert_str(at, &format!("{}.", crate::quote_identifier(schema)));
                } else if relation.schemaname().unwrap_or_default() != schema {
                    return Err(ParseError::sqlstate(ERRCODE_INVALID_SCHEMA_DEFINITION, format!(
                            "CREATE specifies a schema ({}) different from the one being created ({schema})",
                            relation.schemaname().unwrap_or_default()
                        )));
                }
            }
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

/// Whether one of `args` calls an aggregate or window function that is not
/// inside a subquery of the argument.
fn has_aggregate_outside_subqueries(args: ListRef<'_>) -> bool {
    let nodes: Vec<NodeRef<'_>> = args
        .iter()
        .flatten()
        .flat_map(NodeRef::descendants)
        .collect();
    let calls_in_subqueries: Vec<pg_ast::Id<pg_ast::FuncCall>> = nodes
        .iter()
        .filter_map(|node| match node {
            NodeRef::SubLink(subquery) => subquery.subselect(),
            _ => None,
        })
        .flat_map(NodeRef::descendants)
        .filter_map(|node| match node {
            NodeRef::FuncCall(call) => Some(call.id()),
            _ => None,
        })
        .collect();
    nodes.iter().any(|node| match node {
        NodeRef::FuncCall(call) => {
            (call.over().is_some() || is_aggregate_call(*call))
                && !calls_in_subqueries.contains(&call.id())
        }
        _ => false,
    })
}

fn is_aggregate_call(call: View<'_, FuncCall>) -> bool {
    let name = last_string(call.funcname())
        .unwrap_or_default()
        .to_lowercase();
    call.agg_star()
        || call.agg_distinct()
        || call.agg_filter().is_some()
        || !call.agg_order().is_empty()
        || pg_func(&name).is_some_and(|f| f.aggregate)
}

/// The subquery that reads the comment for a call of `obj_description` or
/// `col_description`. None for another function or number of arguments.
fn description_lookup(func_name: &str, args: &[Box<ast::Expr>]) -> Option<ast::Expr> {
    let conditions = match (func_name, args) {
        ("obj_description", [object]) => vec![
            ("objoid", (**object).clone()),
            ("objsubid", integer_literal(0)),
        ],
        ("obj_description", [object, catalog]) => vec![
            ("objoid", (**object).clone()),
            ("classoid", catalog_oid(catalog)),
            ("objsubid", integer_literal(0)),
        ],
        ("col_description", [table, column_number]) => vec![
            ("objoid", (**table).clone()),
            ("classoid", integer_literal(PG_CLASS_OID)),
            ("objsubid", (**column_number).clone()),
        ],
        _ => return None,
    };
    Some(description_subquery(conditions))
}

/// `(SELECT description FROM pg_description WHERE column = value AND ... LIMIT 1)`
/// for the `conditions`, which are pairs of a column and its value.
///
/// The subquery reads pg_description through an inner query that renames
/// its columns, because a value is an expression of the outer query: `oid`
/// in it must not be read as the rowid of pg_description.
fn description_subquery(conditions: Vec<(&str, ast::Expr)>) -> ast::Expr {
    let renamed = |column: &str| exact_name(format!("_turso_{column}"));
    let where_clause = conditions
        .into_iter()
        .map(|(column, value)| {
            let column = ast::Expr::Id(renamed(column));
            ast::Expr::Binary(Box::new(column), ast::Operator::Equals, Box::new(value))
        })
        .reduce(|all, condition| {
            ast::Expr::Binary(Box::new(all), ast::Operator::And, Box::new(condition))
        })
        .map(Box::new);
    let renamed_columns = ["objoid", "classoid", "objsubid", "description"]
        .into_iter()
        .map(|column| {
            ast::ResultColumn::Expr(
                Box::new(ast::Expr::Id(exact_name(column))),
                Some(ast::As::As(renamed(column))),
            )
        })
        .collect();
    let pg_description = ast::Select {
        with: None,
        body: ast::SelectBody {
            select: ast::OneSelect::Select {
                distinctness: None,
                columns: renamed_columns,
                from: Some(ast::FromClause {
                    select: Box::new(ast::SelectTable::Table(
                        ast::QualifiedName::fullname(
                            exact_name("main"),
                            exact_name("pg_description"),
                        ),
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
    ast::Expr::Subquery(Box::new(ast::Select {
        with: None,
        body: ast::SelectBody {
            select: ast::OneSelect::Select {
                distinctness: None,
                columns: vec![ast::ResultColumn::Expr(
                    Box::new(ast::Expr::Id(renamed("description"))),
                    Some(ast::As::ImplicitColumnName(renamed("description"))),
                )],
                from: Some(ast::FromClause {
                    select: Box::new(ast::SelectTable::Select {
                        select: pg_description,
                        alias: None,
                        lateral: false,
                    }),
                    joins: vec![],
                }),
                where_clause,
                group_by: None,
                window_clause: vec![],
            },
            compounds: vec![],
        },
        order_by: vec![],
        limit: Some(ast::Limit {
            expr: Box::new(integer_literal(1)),
            offset: None,
        }),
    }))
}

/// `CASE catalog WHEN 'pg_class' THEN 1259 WHEN 'pg_namespace' THEN 2615 END`:
/// the oid of the catalog named `catalog`.
fn catalog_oid(catalog: &ast::Expr) -> ast::Expr {
    ast::Expr::Case {
        base: Some(Box::new(catalog.clone())),
        when_then_pairs: [
            ("pg_class", PG_CLASS_OID),
            ("pg_namespace", PG_NAMESPACE_OID),
            ("pg_proc", PG_PROC_OID),
        ]
        .iter()
        .map(|(name, oid)| {
            let name = ast::Expr::Literal(ast::Literal::String(format!("'{name}'")));
            (Box::new(name), Box::new(integer_literal(*oid)))
        })
        .collect(),
        else_expr: None,
    }
}

fn integer_literal(value: i64) -> ast::Expr {
    ast::Expr::Literal(ast::Literal::Numeric(value.to_string()))
}

/// PostgreSQL's oid of `pg_class`, the `classoid` of a comment on a relation
/// or on a column.
pub const PG_CLASS_OID: i64 = 1259;

/// PostgreSQL's oid of `pg_namespace`, the `classoid` of a comment on a
/// schema.
pub const PG_NAMESPACE_OID: i64 = 2615;

/// PostgreSQL's oid of `pg_proc`, the `classoid` of a comment on a
/// function.
pub const PG_PROC_OID: i64 = 1255;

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
    let schema_name = if relation.schemaname().unwrap_or_default().is_empty()
        || matches!(
            relation.schemaname().unwrap_or_default(),
            "public" | "pg_catalog"
        ) {
        None
    } else {
        Some(relation.schemaname().unwrap_or_default().to_string())
    };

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
    /// The return type as PostgreSQL names it, such as `uuid` or `int4`.
    pub return_type: String,
    /// The modifiers written after the return type.
    pub return_type_modifiers: Vec<i64>,
    pub volatility: FunctionVolatility,
    /// The body as written, PostgreSQL's `pg_proc.prosrc`.
    pub source: String,
    /// The expression that the body selects, cast to the return type. A
    /// parameter is in it as written: `$1` as a variable, a name as a column.
    pub body: ast::Expr,
    pub hints: FunctionPlannerHints,
    /// The name and number of arguments of each call that the body writes
    /// with the schema pg_catalog, as
    /// [`TranslateResult::catalog_qualified_calls`] has them for a
    /// statement.
    pub catalog_qualified_calls: Vec<(String, usize)>,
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
    /// The type as PostgreSQL names it, such as `text` or `int4`.
    pub type_name: String,
    /// The modifiers written after the type. PostgreSQL checks them and then
    /// ignores them.
    pub type_modifiers: Vec<i64>,
    /// What the body reads for the parameter: the argument, which is the
    /// variable with the parameter's number in this expression, cast to the
    /// parameter's type.
    pub value: ast::Expr,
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
        .zip(1..)
        .map(|(parameter, number)| match parameter {
            Some(NodeRef::FunctionParameter(parameter)) => {
                sql_function_parameter(parameter, number)
            }
            _ => Err(ParseError::internal_error("expected a function parameter")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let return_type = create
        .return_type()
        .ok_or_else(|| ParseError::internal_error("a function without RETURNS"))?;
    // PostgreSQL ignores a type modifier of the return type, as it does for
    // a parameter: a function that returns varchar(2) can return a longer
    // text, and one that returns numeric(5,1) does not round its result.
    let return_type_modifiers = type_name_integer_typmods(return_type)?;
    let mut tree = create.ast().clone();
    tree.get_mut(return_type.id()).typmods = pg_ast::ListId::NIL;
    let return_type = built(&tree, return_type.id())?;
    let return_type_name = written_type_name(return_type)?;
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
    let translator = PostgreSQLTranslator::new();
    let body = translator.translate_function_body(&source, return_type)?;
    Ok(SqlFunctionDefinition {
        parameters,
        return_type: return_type_name,
        return_type_modifiers,
        volatility,
        source,
        body,
        hints,
        catalog_qualified_calls: translator.catalog_qualified_calls.take(),
    })
}

// FIXME(pg-catalog): The value of a parameter is its argument with an explicit cast to the type of the parameter, so a call is found by its number of arguments and takes an argument of any type that the cast converts: `add_one(1.5)` for `add_one(integer)` is 3. PostgreSQL finds a function by the types of the arguments (pg_proc.proargtypes) and converts an argument only with an implicit cast (pg_cast.castcontext 'i'), so that call fails with 42883: the cast from numeric to integer is an assignment cast. A lookup of the function in pg_proc by argument types, with the casts of pg_cast, replaces the explicit cast.
fn sql_function_parameter(
    parameter: View<'_, FunctionParameter>,
    number: i32,
) -> Result<SqlFunctionParameter, ParseError> {
    let type_name = parameter
        .arg_type()
        .ok_or_else(|| ParseError::internal_error("function parameter has no type"))?;
    let type_modifiers = type_name_integer_typmods(type_name)?;
    // PostgreSQL ignores a type modifier of a parameter: an argument for a
    // varchar(3) parameter is not cut to three characters. The type without
    // them is the type name in a copy of the tree, where it has none.
    let mut tree = parameter.ast().clone();
    tree.get_mut(type_name.id()).typmods = pg_ast::ListId::NIL;
    let argument = tree.alloc(pg_ast::ParamRef {
        number,
        location: pg_ast::Loc::UNKNOWN,
    });
    let cast_type = built(&tree, type_name.id())?;
    let type_name_text = written_type_name(cast_type)?;
    let value = PostgreSQLTranslator::new()
        .translate_cast(NodeRef::ParamRef(built(&tree, argument)?), Some(cast_type))?;
    Ok(SqlFunctionParameter {
        name: parameter
            .name()
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        type_name: type_name_text,
        type_modifiers,
        value,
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
    pub argument_types: Option<Vec<String>>,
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
                    Some(NodeRef::TypeName(type_name)) => written_type_name(type_name),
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

/// The name of the type `type_name` of a function's signature as the
/// statement wrote it, with a `[]` for each array dimension.
fn written_type_name(type_name: View<'_, TypeName>) -> Result<String, ParseError> {
    Ok(PostgreSQLTranslator::new()
        .read_type_name(type_name)?
        .sql_name())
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

/// `CAST(expr AS TEXT)`.
fn text_cast(expr: ast::Expr) -> ast::Expr {
    ast::Expr::Cast {
        expr: Box::new(expr),
        type_name: Some(ast::Type {
            namespace: None,
            name: "TEXT".to_string(),
            size: None,
            array_dimensions: 0,
        }),
    }
}

fn exact_name(name: impl Into<String>) -> ast::Name {
    ast::Name::exact(name.into())
}

/// The pattern and ESCAPE string of a SIMILAR TO, when both are string
/// literals. pg_query passes them as the arguments of
/// similar_to_escape(pattern[, escape]); without ESCAPE, `\` is the escape.
fn similar_to_literal_args(rhs: Option<NodeRef<'_>>) -> Option<(&str, &str)> {
    let Some(NodeRef::FuncCall(call)) = rhs else {
        return None;
    };
    let mut args = call.args().iter().map(|arg| match constant(arg) {
        Some(Val::Sval(s)) => Some(s),
        _ => None,
    });
    let pattern = args.next()??;
    let escape = match args.next() {
        Some(escape) => escape?,
        None => "\\",
    };
    Some((pattern, escape))
}

/// Convert a SQL SIMILAR TO pattern to a regex anchored with ^(?:...)$, as
/// PostgreSQL's similar_to_escape() does. `%` → `.*`, `_` → `.`, `(` → `(?:`,
/// and `.`, `^`, `$` and `\`, which are literals in SIMILAR TO, are escaped;
/// other regex metacharacters are kept as-is. `escape` is the ESCAPE string: one
/// character, or empty for none. The escape character followed by `"`
/// separates the pattern into the parts that substring() would return.
pub fn similar_to_regex(pattern: &str, escape: &str) -> Result<String, ParseError> {
    let mut escape_chars = escape.chars();
    let escape = match (escape_chars.next(), escape_chars.next()) {
        (escape, None) => escape,
        _ => {
            return Err(ParseError::sqlstate(
                ERRCODE_INVALID_ESCAPE_SEQUENCE,
                "invalid escape string: Escape string must be empty or one character.".to_string(),
            ))
        }
    };
    let mut regex = String::with_capacity(pattern.len() + 8);
    regex.push_str("^(?:");
    let mut in_bracket = false;
    let mut separators = 0;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if in_bracket {
            // Like PostgreSQL, a custom escape character escapes the next
            // character inside brackets too, and there `"` is not a separator.
            if Some(c) == escape && c != '\\' {
                if let Some(next) = chars.next() {
                    regex.push('\\');
                    regex.push(next);
                }
                continue;
            }
            if c == '\\' && escape != Some('\\') {
                regex.push('\\');
            }
            regex.push(c);
            if c == ']' {
                in_bracket = false;
            }
            continue;
        }
        if Some(c) == escape {
            match chars.next() {
                Some('"') => {
                    regex.push_str(match separators {
                        0 => "){1,1}?(",
                        1 => "){1,1}(?:",
                        _ => {
                            return Err(ParseError::sqlstate(ERRCODE_INVALID_USE_OF_ESCAPE_CHARACTER, "SQL regular expression may not contain more than two escape-double-quote separators".to_string()))
                        }
                    });
                    separators += 1;
                }
                Some(next) => {
                    regex.push('\\');
                    regex.push(next);
                }
                None => {}
            }
            continue;
        }
        match c {
            '%' => regex.push_str(".*"),
            '_' => regex.push('.'),
            '(' => regex.push_str("(?:"),
            '.' | '^' | '$' | '\\' => {
                regex.push('\\');
                regex.push(c);
            }
            '[' => {
                in_bracket = true;
                regex.push(c);
                if chars.peek() == Some(&'^') {
                    regex.push(chars.next().unwrap());
                }
                if chars.peek() == Some(&']') {
                    regex.push(chars.next().unwrap());
                }
            }
            _ => regex.push(c),
        }
    }
    regex.push_str(")$");
    Ok(regex)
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

fn reject_temporary(relation: View<'_, RangeVar>, what: &str) -> Result<(), ParseError> {
    if relation.relpersistence() == b't' {
        return Err(ParseError::not_supported(what));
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

fn reject_column_def_clauses(col_def: View<'_, ColumnDef>) -> Result<(), ParseError> {
    if col_def
        .coll_clause()
        .is_some_and(|c| !is_binary_collation(c.collname()))
    {
        return Err(ParseError::not_supported(
            "a non-binary COLLATE on a column definition",
        ));
    }
    Ok(())
}

fn reject_index_elem_clauses(elem: View<'_, IndexElem>, context: &str) -> Result<(), ParseError> {
    if !elem.collation().is_empty() && !is_binary_collation(elem.collation()) {
        return Err(ParseError::not_supported(format!(
            "a non-binary COLLATE in {context}"
        )));
    }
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

/// Refuses a VALUES list that is an input of a set operation when a column of
/// it has only string literals, NULLs and parameters.
// FIXME(pg-catalog): PostgreSQL gives such a column the type text before the
// set operation reads it (select_common_type). The engine reads the values
// as untyped inputs of the set operation. An expression tree that carries
// PostgreSQL types replaces this refusal.
fn refuse_untyped_values_column(stmt: View<'_, SelectStmt>) -> Result<(), ParseError> {
    let rows: Vec<ListRef<'_>> = stmt
        .values_lists()
        .iter()
        .filter_map(|row| match row {
            Some(NodeRef::List(list)) => Some(list.items()),
            _ => None,
        })
        .collect();
    fn is_untyped(value: Option<NodeRef<'_>>) -> bool {
        match value {
            Some(NodeRef::ParamRef(_)) => true,
            Some(NodeRef::CollateClause(collate)) => is_untyped(collate.arg()),
            _ => is_untyped_literal(value),
        }
    }
    let columns = rows.first().map_or(0, |row| row.len());
    let has_untyped_column = (0..columns).any(|column| {
        rows.iter()
            .all(|row| row.get(column).is_some_and(is_untyped))
    });
    if has_untyped_column {
        return Err(ParseError::not_supported(
            "a VALUES list in a set operation with a column of only string literals, NULLs or parameters",
        )
        .with_hint("Cast a value of the column to its type, such as 'a'::text."));
    }
    Ok(())
}

fn has_own_select_clauses(stmt: View<'_, SelectStmt>) -> bool {
    !stmt.sort_clause().is_empty()
        || stmt.limit_count().is_some()
        || stmt.limit_offset().is_some()
        || stmt.with_clause().is_some()
        || !stmt.locking_clause().is_empty()
}

fn same_operator_leaves<'a>(
    stmt: View<'a, SelectStmt>,
    op: pg_ast::SetOperation,
    all: bool,
    leaves: &mut Vec<View<'a, SelectStmt>>,
) -> bool {
    if !is_set_operation(stmt) {
        leaves.push(stmt);
        return true;
    }
    if stmt.op() != op || stmt.all() != all || has_own_select_clauses(stmt) {
        return false;
    }
    match (stmt.larg(), stmt.rarg()) {
        (Some(larg), Some(rarg)) => {
            same_operator_leaves(larg, op, all, leaves)
                && same_operator_leaves(rarg, op, all, leaves)
        }
        _ => false,
    }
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
        (other, _) => Err(ParseError::sqlstate(
            ERRCODE_FEATURE_NOT_SUPPORTED,
            format!("Unsupported set operation: {other:?}"),
        )),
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

// FIXME(pg-catalog): This guesses from the shape of the second argument whether substring() resolves to the pg_proc entry substring(text, text), which takes a regular expression, instead of substring(text, integer). Function resolution in pg_proc on a typed expression tree replaces this.
fn is_text_pattern(node: Option<NodeRef<'_>>) -> bool {
    match node {
        Some(NodeRef::AConst(c)) if matches!(c.val(), Some(Val::Sval(_))) => true,
        Some(NodeRef::TypeCast(cast)) => cast.type_name().is_some_and(|t| {
            extract_key_columns(t.names()).is_ok_and(|names| {
                names.last().is_some_and(|name| {
                    matches!(
                        name.to_ascii_lowercase().as_str(),
                        "text" | "varchar" | "bpchar" | "name"
                    )
                })
            })
        }),
        Some(NodeRef::AExpr(expr)) => expr
            .name()
            .iter()
            .any(|n| matches!(n, Some(NodeRef::String(s)) if s.sval() == "||")),
        _ => false,
    }
}

/// Whether an argument of the function `name` can be the row of a table.
// FIXME(pg-catalog): This hand-codes the functions of pg_proc that tursopg
// runs with a parameter that takes a row: the proargtypes of to_json and
// to_jsonb are (anyelement), and those of row_to_json are (record) and
// (record, boolean). Function resolution in pg_proc replaces this list.
fn takes_row(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "to_json" | "to_jsonb" | "row_to_json"
    )
}

/// Fails when an argument of a function that takes a row names a function in
/// FROM that returns one value for each row, as `g` and `g.*` do after
/// `FROM generate_series(1, 2) g(n)`. PostgreSQL reads such a name as the
/// value. tursopg makes a subquery of the function, and the engine reads the
/// name of a subquery as its row, which gives `{"n":1}` where PostgreSQL
/// gives `1`.
///
/// The translator does not know which item of which FROM clause a name is.
/// It refuses a name that such a function has anywhere in the statement. A
/// name without `.*` that is also the name of the column of the function is
/// the column, which is the value, and is not refused.
fn check_row_arguments<'a>(
    nodes: impl Iterator<Item = NodeRef<'a>> + Clone,
) -> Result<(), ParseError> {
    let value_functions: Vec<ValueFunction<'_>> = nodes
        .clone()
        .filter_map(|node| match node {
            NodeRef::RangeFunction(function) => value_function(function),
            _ => None,
        })
        .collect();
    if value_functions.is_empty() {
        return Ok(());
    }
    for node in nodes {
        let NodeRef::FuncCall(call) = node else {
            continue;
        };
        let Some(name) = last_string(call.funcname()).filter(|name| takes_row(name)) else {
            continue;
        };
        for arg in call.args() {
            let Some(NodeRef::ColumnRef(column)) = arg else {
                continue;
            };
            let fields: Vec<_> = column.fields().iter().collect();
            let named = match fields.as_slice() {
                [table] => string_value(*table).and_then(|table| {
                    value_functions
                        .iter()
                        .find(|function| function.name == table && function.column != table)
                }),
                [table, Some(NodeRef::AStar(_))] => string_value(*table).and_then(|table| {
                    value_functions
                        .iter()
                        .find(|function| function.name == table)
                }),
                _ => None,
            };
            if let Some(function) = named {
                return Err(ParseError::not_supported(format!(
                    "the name of a function in FROM as an argument of {name}()"
                ))
                .with_hint(format!(
                    "Name the column of the function: {}.{}.",
                    function.name, function.column
                )));
            }
        }
    }
    Ok(())
}

/// A function in FROM that returns one value for each row: the name that the
/// query gives the function, and the name of its column.
struct ValueFunction<'a> {
    name: &'a str,
    column: &'a str,
}

/// The names of the function in FROM `function` when it returns one value for
/// each row. None for a function that returns rows of columns, and WITH
/// ORDINALITY makes rows of two columns.
// FIXME(pg-catalog): This hand-codes the functions that tursopg runs in FROM
// whose prorettype in pg_proc is the type of one value: generate_series
// (integer, bigint, numeric, timestamp or timestamptz), unnest(anyarray)
// (anyelement), current_schema and current_database (name), and version
// (text). The prorettype of the others is record. A lookup of prorettype in
// pg_proc replaces this list.
fn value_function(function: View<'_, RangeFunction>) -> Option<ValueFunction<'_>> {
    if function.ordinality() {
        return None;
    }
    let items: Vec<_> = function.functions().iter().collect();
    let [item] = items.as_slice() else {
        return None;
    };
    let call = match (*item)? {
        NodeRef::List(list) => match list.items().first()?? {
            NodeRef::FuncCall(call) => call,
            _ => return None,
        },
        NodeRef::FuncCall(call) => call,
        _ => return None,
    };
    let function_name = call.funcname().last().and_then(string_value)?;
    let returns_value = match function_name {
        "generate_series" | "current_schema" | "current_database" | "version" => true,
        "unnest" => call.args().len() == 1,
        _ => false,
    };
    if !returns_value {
        return None;
    }
    let name = function
        .alias()
        .map_or(function_name, |alias| alias.aliasname().unwrap_or_default());
    let column = function
        .alias()
        .and_then(|alias| alias.colnames().first())
        .and_then(string_value)
        .unwrap_or(name);
    Some(ValueFunction { name, column })
}

/// The value of a constant, or None for NULL and for any other node.
fn constant(node: Option<NodeRef<'_>>) -> Option<Val<'_>> {
    match node {
        Some(NodeRef::AConst(constant)) => constant.val(),
        _ => None,
    }
}

/// The text of a String node, or None for any other node.
fn string_value(node: Option<NodeRef<'_>>) -> Option<&str> {
    match node {
        Some(NodeRef::String(string)) => Some(string.sval()),
        _ => None,
    }
}

/// The table `t` of a column reference `t.*`, or None for any other node.
fn table_star(node: Option<NodeRef<'_>>) -> Option<String> {
    let Some(NodeRef::ColumnRef(column_ref)) = node else {
        return None;
    };
    match column_ref.fields().iter().collect::<Vec<_>>().as_slice() {
        [Some(NodeRef::String(table)), Some(NodeRef::AStar(_))] => Some(table.sval().to_string()),
        _ => None,
    }
}

/// The numbers of arguments that the function `name` takes, when its first
/// parameter is polymorphic: PostgreSQL takes its type from the argument.
// FIXME(pg-catalog): This hand-codes the proargtypes of to_json and to_jsonb
// in pg_proc, which are (anyelement), and of array_to_json, which are
// (anyarray) and (anyarray, boolean). Function resolution in pg_proc, which
// refuses an argument of the type unknown for a polymorphic parameter,
// replaces this list.
fn polymorphic_argument_counts(name: &str) -> Option<std::ops::RangeInclusive<usize>> {
    match name.to_ascii_lowercase().as_str() {
        "to_json" | "to_jsonb" => Some(1..=1),
        "array_to_json" => Some(1..=2),
        _ => None,
    }
}

/// Whether `node` is a quoted literal or NULL without a type. PostgreSQL gives
/// such a literal the type unknown until something decides its type.
fn is_untyped_literal(node: Option<NodeRef<'_>>) -> bool {
    matches!(
        node,
        Some(NodeRef::AConst(c)) if c.isnull() || matches!(c.val(), Some(Val::Sval(_)))
    )
}

/// The error PostgreSQL reports for `f(*)` when the function named by
/// `names` is neither an aggregate nor a window function. The name is
/// written as the statement qualifies it.
fn star_argument_error(names: ListRef<'_>) -> ParseError {
    let name = match extract_key_columns(names) {
        Ok(names) => names.join("."),
        Err(error) => return error,
    };
    ParseError::sqlstate(
        ERRCODE_WRONG_OBJECT_TYPE,
        format!("{name}(*) specified, but {name} is not an aggregate function"),
    )
}

fn no_such_function(name: &str) -> ParseError {
    ParseError::sqlstate(
        ERRCODE_UNDEFINED_FUNCTION,
        format!("no such function: {name}"),
    )
}

/// The name of a function call, in the FROM clause or in an expression. A
/// function of a schema other than the catalog is one that a user defined,
/// and is named `schema.function`, which is how the frontend looks it up.
fn function_name(names: ListRef<'_>) -> Result<String, ParseError> {
    if let [schema, name] = extract_key_columns(names)?.as_slice() {
        if !is_pg_catalog(schema) {
            let qualified_name = qualified_function_name(schema, name);
            // CREATE FUNCTION refuses a name with a dot, which would read
            // as another schema and function.
            if schema.contains(QUALIFIED_FUNCTION_NAME_SEPARATOR)
                || name.contains(QUALIFIED_FUNCTION_NAME_SEPARATOR)
            {
                return Err(no_such_function(&qualified_name));
            }
            return Ok(qualified_name);
        }
    }
    let name = object_name(names, is_pg_catalog, "function")?;
    if name.contains(QUALIFIED_FUNCTION_NAME_SEPARATOR) {
        return Err(no_such_function(&name));
    }
    // libpg_query lowercases unquoted names, so an uppercase letter means the
    // name was quoted. PostgreSQL matches function names exactly and every
    // function tursopg provides has a lowercase name, so a quoted name like
    // "LOWER" names no function. Reject it here because core, like SQLite,
    // matches function names without regard to case.
    if name.bytes().any(|b| b.is_ascii_uppercase())
        || FUNCTIONS_USER_SQL_CANNOT_CALL.contains(&name.as_str())
    {
        return Err(ParseError::sqlstate(
            ERRCODE_UNDEFINED_FUNCTION,
            format!("no such function: {name}"),
        ));
    }
    Ok(name)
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

/// FIXME(pg-catalog): A call of jsonb_delete by name is refused because tursopg cannot check the types of its arguments as PostgreSQL does: a string literal and a text value both have the type text in core, and only the literal is jsonb input for PostgreSQL. Core still calls the function for the operator `-`, whose rows check the types. Argument types from pg_proc, checked when the statement is planned, replace this, and jsonb_delete leaves the list.
/// tursopg functions that user SQL cannot call: the translator, the
/// operators and the engine call them. PostgreSQL does not have
/// int8_out_of_range, pg_cast and record. The engine writes a call of record
/// for the row of a table that is an argument of a function.
const FUNCTIONS_USER_SQL_CANNOT_CALL: &[&str] =
    &["int8_out_of_range", "pg_cast", "jsonb_delete", "record"];

// FIXME(pg-collation): This hand-codes the pg_collation entries that compare bytes (C, POSIX, ucs_basic) and counts default among them, where PostgreSQL's default collation is the one of the database (pg_database.datcollate, en_US.utf8 in the postgres:18 image). It matches the names without regard to case, so it accepts `COLLATE C`, which PostgreSQL folds to "c" and refuses. A lookup in a pg_collation table replaces this.
fn is_binary_collation(collname: ListRef<'_>) -> bool {
    let Ok(names) = extract_key_columns(collname) else {
        return false;
    };
    unqualified_name(&names, is_pg_catalog).is_some_and(|name| {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "c" | "posix" | "default" | "ucs_basic"
        )
    })
}

/// Whether `collname` names the default collation, which leaves an
/// expression's collation as it is.
fn is_default_collation(collname: ListRef<'_>) -> bool {
    let Ok(names) = extract_key_columns(collname) else {
        return false;
    };
    unqualified_name(&names, is_pg_catalog).is_some_and(|name| name.eq_ignore_ascii_case("default"))
}

// Trees that the translator builds. A few statements are translated as a
// tree that their text does not write: a cast around an argument, or the
// statement with a part moved or added. pg_query's trees are values that
// the translator copies and changes. A parse here is an arena that it only
// reads, so such a tree is built in a copy of the arena, where the ids of
// the parse name the same nodes, or, when it takes no part of the parse, in
// an arena of its own (PG_PARSER_PORT.md, "Trees the translator builds").

/// A String node holding `value`, added to `tree`.
fn alloc_string(tree: &mut pg_ast::Ast, value: &str) -> Result<pg_ast::NodeId, ParseError> {
    let sval = tree
        .strs_mut()
        .push(value)
        .map_err(|_| ParseError::internal_error("no room for a string in the tree"))?;
    Ok(tree.alloc(pg_ast::PgString { sval }).node())
}

/// A list of String nodes, as a qualified name is written, added to `tree`.
fn alloc_names(tree: &mut pg_ast::Ast, names: &[&str]) -> Result<pg_ast::ListId, ParseError> {
    let items = names
        .iter()
        .map(|name| alloc_string(tree, name).map(Some))
        .collect::<Result<Vec<_>, _>>()?;
    tree.lists_mut().new_list(&items).map_err(list_too_long)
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

/// The node `id` of `tree`, which holds it: a node of the parse that `tree`
/// copies, or one added to it.
fn built<T: pg_ast::NodeKind>(
    tree: &pg_ast::Ast,
    id: pg_ast::Id<T>,
) -> Result<View<'_, T>, ParseError> {
    View::new(tree, id).ok_or_else(|| ParseError::internal_error("a node missing from its tree"))
}

/// The stored node `id` of `tree`, to change and add as a new node.
fn stored<T: pg_ast::NodeKind + Copy>(
    tree: &pg_ast::Ast,
    id: pg_ast::Id<T>,
) -> Result<T, ParseError> {
    tree.try_get::<T>(id.node())
        .copied()
        .ok_or_else(|| ParseError::internal_error("a node missing from its tree"))
}

#[cfg(test)]
#[path = "../translator/tests.rs"]
mod tests;
