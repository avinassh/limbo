//! Translates every statement of a corpus, and writes one line per statement:
//! what the translator made, or the error. Built once with pg_query and once
//! with the feature `pg_parser`, it writes two files that `diff` can compare.
//! `postgres/parser/compare_translations.py` builds both, runs both on two
//! corpora and prints a summary of the differences.
//!
//! The corpus is one of:
//! - a `.jsonl` file with one statement per line in its field `text`, such as
//!   the regression corpus that turso-pg-parser's `pg-difftest corpus` writes;
//! - a directory of `.sqltest` files, whose setup blocks and tests give their
//!   SQL.
//!
//! Each text goes through what a session does with a simple query: the
//! build's `split_statements`, then `parse` and the translator for each
//! statement. The translator has none of the checks that a session gives it
//! with a connection. A line is
//!
//! ```text
//! <index>\t<label>\t<statement>\t<outcome>
//! ```
//!
//! The index is the text's place in the corpus, from 1, with `.<k>` for the
//! `k`th statement of a text that has more than one. The label says where the
//! text comes from, and the statement is the text of the statement, quoted
//! as Rust's `Debug` quotes it. The outcome is one of:
//!
//! - `ok <TranslateResult>`, the translator's result in its `Debug` form;
//! - `error <step> <SQLSTATE> "<message>"`, with ` hint "<hint>"` when the
//!   error has one. The step is `split`, `parse` or `translate`. An error
//!   without a SQLSTATE, such as pg_query's own errors, has `none`, and its
//!   message is the error's `Display` form; when the error has more fields,
//!   its `Debug` form follows;
//! - `panic <step> "<message>"`;
//! - `no statement`, for a text that has only white space and comments.
//!
//! The `Debug` form has no addresses, and the result has no hash maps, so a
//! line depends only on the statement and the build.

use std::fmt::Write as _;
use std::io::{BufWriter, Write as _};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use turso_pg_parser::translator::PostgreSQLTranslator;
use turso_pg_parser::{parse, split_statements, ParseError};

/// A pg_query tree is at most 100 levels deep, and the feature `pg_parser`
/// refuses a deeper one, but a debug build of the recursive translator can
/// need more than the 2 MiB of a test thread for such a tree.
const STACK_SIZE: usize = 256 * 1024 * 1024;

#[test]
#[ignore = "writes a file of translations: TRANSLATE_CORPUS names the corpus and TRANSLATE_OUT the file; compare_translations.py runs it"]
fn translate_corpus() {
    let corpus = PathBuf::from(std::env::var("TRANSLATE_CORPUS").expect("TRANSLATE_CORPUS"));
    let out = PathBuf::from(std::env::var("TRANSLATE_OUT").expect("TRANSLATE_OUT"));
    let texts = read_corpus(&corpus);
    let lines = std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || translate_all(&texts))
        .expect("spawn the thread that translates")
        .join()
        .expect("the thread that translates");
    let mut file = BufWriter::new(std::fs::File::create(&out).expect("create TRANSLATE_OUT"));
    for line in &lines {
        writeln!(file, "{line}").expect("write TRANSLATE_OUT");
    }
    file.flush().expect("write TRANSLATE_OUT");
    eprintln!("{} lines in {}", lines.len(), out.display());
}

/// A text of the corpus, with where it comes from.
struct Text {
    label: String,
    sql: String,
}

fn read_corpus(path: &Path) -> Vec<Text> {
    if path.is_dir() {
        let mut files = Vec::new();
        find_sqltest_files(path, &mut files);
        files.sort();
        files
            .iter()
            .flat_map(|file| read_sqltest_file(path, file))
            .collect()
    } else {
        read_jsonl(path)
    }
}

fn find_sqltest_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("read a corpus directory") {
            let path = entry.expect("read a corpus directory").path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "sqltest") {
                files.push(path);
            }
        }
    }
}

fn read_sqltest_file(root: &Path, file: &Path) -> Vec<Text> {
    let source = std::fs::read_to_string(file).expect("read a .sqltest file");
    let relative = file.strip_prefix(root).unwrap_or(file).display();
    let blocks = sqltest::parser::setup_and_test_sql(&source)
        .unwrap_or_else(|e| panic!("{relative} does not parse: {e}"));
    blocks
        .into_iter()
        .map(|block| {
            let mut label = format!("{relative} {} {}", block.kind, block.name);
            if let Some(backend) = block.backend {
                write!(label, " @backend {backend}").expect("write to a String");
            }
            Text {
                label,
                sql: block.sql,
            }
        })
        .collect()
}

fn read_jsonl(path: &Path) -> Vec<Text> {
    let source = std::fs::read_to_string(path).expect("read the corpus");
    source
        .lines()
        .enumerate()
        .map(|(n, line)| {
            let value: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("line {} of the corpus: {e}", n + 1));
            let field = |name: &str| value.get(name).and_then(|v| v.as_str());
            let sql = field("text")
                .unwrap_or_else(|| panic!("line {} of the corpus has no text", n + 1))
                .to_string();
            let file = field("file").map_or("", |f| f.rsplit('/').next().unwrap_or(f));
            let label = match value.get("line").and_then(|v| v.as_u64()) {
                Some(line) => format!("{file}:{line}"),
                None => file.to_string(),
            };
            Text { label, sql }
        })
        .collect()
}

fn translate_all(texts: &[Text]) -> Vec<String> {
    // A panic is part of the outcome: keep the default hook from printing
    // each one.
    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let mut lines = Vec::new();
    for (n, text) in texts.iter().enumerate() {
        let index = n + 1;
        let label = &text.label;
        let statements = match catch(|| split_statements(&text.sql)) {
            Err(message) => Err(panic_outcome("split", &message)),
            Ok(Err(e)) => Err(error_outcome("split", &e)),
            Ok(Ok(statements)) => Ok(statements),
        };
        match statements.as_deref() {
            Err(outcome) => lines.push(line(index, label, &text.sql, outcome)),
            Ok([]) => lines.push(line(index, label, &text.sql, "no statement")),
            Ok([statement]) => lines.push(line(index, label, statement, &translate(statement))),
            Ok(statements) => {
                for (k, statement) in statements.iter().enumerate() {
                    let index = format!("{index}.{}", k + 1);
                    lines.push(line(index, label, statement, &translate(statement)));
                }
            }
        }
    }
    panic::set_hook(hook);
    lines
}

fn translate(sql: &str) -> String {
    let parsed = match catch(|| parse(sql)) {
        Err(message) => return panic_outcome("parse", &message),
        Ok(Err(e)) => return error_outcome("parse", &e),
        Ok(Ok(parsed)) => parsed,
    };
    let translated = catch(|| {
        PostgreSQLTranslator::new()
            .with_source_text(sql)
            .translate_with_prereqs(&parsed)
    });
    match translated {
        Err(message) => panic_outcome("translate", &message),
        Ok(Err(e)) => error_outcome("translate", &e),
        Ok(Ok(result)) => format!("ok {result:?}"),
    }
}

fn catch<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    panic::catch_unwind(AssertUnwindSafe(f)).map_err(|payload| {
        payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic without a message".to_string())
    })
}

fn panic_outcome(step: &str, message: &str) -> String {
    format!("panic {step} {message:?}")
}

fn error_outcome(step: &str, error: &ParseError) -> String {
    match error {
        ParseError::Sqlstate {
            sqlstate,
            message,
            hint,
        } => {
            let mut outcome = format!("error {step} {sqlstate} {message:?}");
            if let Some(hint) = hint {
                write!(outcome, " hint {hint:?}").expect("write to a String");
            }
            outcome
        }
        ParseError::PgQuery(_) => format!("error {step} none {:?}", error.to_string()),
        ParseError::SchemaQualifiedName { .. } | ParseError::UnresolvedFunctionType { .. } => {
            format!("error {step} none {:?} {error:?}", error.to_string())
        }
    }
}

/// One line of the output. A `Debug` form escapes line breaks and tabs in
/// strings; the replacements keep any other on the same line.
fn line(index: impl std::fmt::Display, label: &str, statement: &str, outcome: &str) -> String {
    let outcome = outcome.replace('\n', "\\n").replace('\t', "\\t");
    format!("{index}\t{label}\t{statement:?}\t{outcome}")
}
