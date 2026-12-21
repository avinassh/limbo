use pg_ast::view::NodeRef;
use pg_grammar_tables::active::tok;

use crate::ParseError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyToStdout {
    pub schema: Option<String>,
    pub table: String,
    pub columns: Vec<String>,
}

pub fn parse_copy_to_stdout(sql: &str) -> Result<Option<CopyToStdout>, ParseError> {
    let parsed = crate::parse(sql)?;
    if parsed.statements().len() > 1 {
        return Err(ParseError::sqlstate(
            turso_pg_catalog::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
            "expected one statement",
        ));
    }
    try_extract_copy_to_stdout(sql, &parsed)
}

pub(crate) fn try_extract_copy_to_stdout(
    sql: &str,
    parsed: &crate::ParseResult,
) -> Result<Option<CopyToStdout>, ParseError> {
    let Some(NodeRef::CopyStmt(copy)) = crate::first_statement(parsed) else {
        return Ok(None);
    };
    if copy.is_from() {
        return Ok(None);
    }
    if parsed.statements().len() > 1 {
        return Err(ParseError::sqlstate(
            turso_pg_catalog::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
            "expected one statement",
        ));
    }
    if copy.is_program() {
        return Err(ParseError::not_supported("COPY TO PROGRAM"));
    }
    if copy.filename().is_some_and(|filename| !filename.is_empty()) {
        return Err(ParseError::sqlstate(
            turso_pg_catalog::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
            "COPY TO only supports STDOUT",
        )
        .with_hint("Use COPY ... TO STDOUT and write the file in the client (psql \\copy)."));
    }
    let table = copy.relation().ok_or_else(|| {
        ParseError::sqlstate(
            turso_pg_catalog::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
            "COPY TO STDOUT only supports a table, not a query",
        )
    })?;
    // The tree tells TO '' (an empty file name) from TO STDOUT (none), but
    // not TO STDOUT from TO STDIN: gram.y's copy_file_name gives both a
    // NULL file name. The token after TO tells them apart.
    let scanned = crate::scan(sql)?;
    let destination = scanned
        .tokens()
        .iter()
        .map(|token| token.code)
        .skip_while(|code| *code != tok::TO)
        .nth(1);
    if destination != Some(tok::STDOUT) {
        return Err(ParseError::sqlstate(
            turso_pg_catalog::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
            "COPY TO only supports STDOUT",
        ));
    }
    if table.catalogname().is_some() {
        return Err(ParseError::sqlstate(
            turso_pg_catalog::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
            "COPY cannot name another database",
        ));
    }
    let mut format_seen = false;
    for option in copy.options() {
        let Some(NodeRef::DefElem(option)) = option else {
            unreachable!("COPY options are DefElem nodes");
        };
        if option.defname() != Some("format") {
            return Err(ParseError::not_supported(format!(
                "COPY TO STDOUT option '{}'",
                option.defname().unwrap_or_default()
            )));
        }
        if format_seen {
            return Err(ParseError::syntax_error(
                "COPY format was specified more than once",
            ));
        }
        format_seen = true;
        match option.arg() {
            Some(NodeRef::String(format)) if format.sval() == "text" => {}
            _ => {
                return Err(ParseError::sqlstate(
                    turso_pg_catalog::errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
                    "COPY TO STDOUT only supports text format",
                ))
            }
        }
    }
    let mut columns = Vec::with_capacity(copy.attlist().len());
    for column in copy.attlist() {
        let Some(NodeRef::String(column)) = column else {
            unreachable!("COPY column names are String nodes");
        };
        if columns.iter().any(|seen| seen == column.sval()) {
            return Err(ParseError::sqlstate(
                turso_pg_catalog::errcodes::ERRCODE_DUPLICATE_COLUMN,
                format!(
                    "COPY column '{}' was specified more than once",
                    column.sval()
                ),
            ));
        }
        columns.push(column.sval().to_string());
    }
    Ok(Some(CopyToStdout {
        schema: table.schemaname().map(str::to_string),
        table: table.relname().unwrap_or_default().to_string(),
        columns,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_to_stdout_preserves_identifiers_and_column_order() {
        assert_eq!(
            parse_copy_to_stdout(
                r#"/* export */ COPY "Odd Schema"."A""B;C" ("Email", id) TO /* destination */ stdout WITH (FORMAT text)"#,
            )
            .unwrap(),
            Some(CopyToStdout {
                schema: Some("Odd Schema".to_owned()),
                table: "A\"B;C".to_owned(),
                columns: vec!["Email".to_owned(), "id".to_owned()],
            })
        );

        assert_eq!(
            parse_copy_to_stdout("copy USERS to stdout").unwrap(),
            Some(CopyToStdout {
                schema: None,
                table: "users".to_owned(),
                columns: Vec::new(),
            })
        );
    }

    #[test]
    fn copy_to_stdout_rejects_unsupported_forms() {
        for (sql, error) in [
            ("COPY users TO '/tmp/export'", "STDOUT"),
            ("COPY users TO ''", "STDOUT"),
            ("COPY stdout (stdout) TO ''", "STDOUT"),
            ("COPY users TO PROGRAM 'cat'", "PROGRAM"),
            ("COPY (SELECT * FROM users) TO STDOUT", "table"),
            ("COPY other.public.users TO STDOUT", "database"),
            ("COPY users (id, id) TO STDOUT", "more than once"),
            ("COPY users TO STDOUT (FORMAT csv)", "text"),
            ("COPY BINARY users TO STDOUT", "text"),
            ("COPY users TO STDOUT (DELIMITER ',')", "delimiter"),
            ("COPY users TO STDOUT (HEADER)", "header"),
            ("COPY users TO STDOUT (NULL '')", "null"),
            (
                "COPY users TO STDOUT (FORMAT text, FORMAT text)",
                "more than once",
            ),
            ("COPY users TO STDOUT; SELECT 1", "one statement"),
        ] {
            let actual = parse_copy_to_stdout(sql).unwrap_err().to_string();
            assert!(actual.contains(error), "{sql}: {actual}");
        }
    }

    #[test]
    fn copy_to_stdout_leaves_other_statements_unchanged() {
        for sql in [
            "SELECT 'COPY users TO STDOUT'",
            "COPY users FROM STDIN",
            "COPY users FROM '/tmp/import'",
            "",
        ] {
            assert_eq!(parse_copy_to_stdout(sql).unwrap(), None, "{sql}");
        }
    }
}
