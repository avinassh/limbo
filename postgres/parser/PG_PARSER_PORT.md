# turso_pg_parser on turso-pg-parser

turso_pg_parser parses PostgreSQL with pg_query: libpg_query, a patched
copy of PostgreSQL's parser, whose trees reach Rust as protobuf. The
feature `pg_parser` parses with turso-pg-parser instead: a Rust port of
PostgreSQL's scanner and grammar, whose trees, statement boundaries and
errors are PostgreSQL's own (it compares them with vanilla PostgreSQL,
statement by statement, on about 570,000 statements). It builds one
PostgreSQL major at a time, 18 by default, which is what turso gets. This
note is for reviewers of the port.

## Running it

The feature is off by default. Each crate that reaches the parser has a
feature of the same name that turns it on:

```bash
cargo test -p turso_pg_parser --no-default-features --features pg_parser
cargo test -p turso_pg --features pg_parser
cargo test -p turso_pg_server --features pg_parser
cargo test -p tursopg --features pg_parser
cargo test -p turso_pg_tests --features pg_parser
make -C postgres/conformance run FEATURES=pg_parser
make -C postgres/conformance run-embedded FEATURES=pg_parser
```

When both `pg_query` and `pg_parser` are on, `pg_parser` wins. So
`--all-features`, which CI's clippy and nextest jobs use, builds and tests
the new path, not pg_query's.

turso-pg-parser's four crates (`pg-parser`, `pg-ast`, `pg-lexer`,
`pg-grammar-tables`) have no dependencies. The root `Cargo.toml` names
them as git dependencies on the commit the port was tested against
(`504962b50e2e` of https://github.com/avinassh/pg_parser); a release would name versions.

## Layout

lib.rs keeps every item that does not read a parse tree, and compiles the
rest only without the feature. The modules that read trees have a second
version under `pg_parser/`, with the same names, signatures and docs,
which the feature compiles in their place:

| pg_query path | pg_parser path |
|---|---|
| `lib.rs` (the items that read trees) | `pg_parser/lib.rs` |
| `translator.rs`, `translator/type_names.rs` | `pg_parser/translator.rs`, `pg_parser/translator/type_names.rs` |
| `cmdtag.rs`, `copy.rs`, `create_function.rs`, `names.rs`, `policy_condition.rs`, `prepared.rs`, `type_name.rs` | the same names under `pg_parser/` |

The commit series first copies each module unchanged, then ports it, so
each port reads as a diff against the code it ports. The translator's
tests (`translator/tests.rs`) run on both paths.

## Reading trees

The trees are read through `pg_ast::view`. Every accessor is named as
pg_query.rs names the field, so the port is mostly mechanical:

| pg_query | pg_ast::view |
|---|---|
| `&Node`, then `node.node: Option<NodeEnum>` | `Option<NodeRef>` |
| a protobuf struct | `View<T>`, a node id and the arena |
| `Vec<Node>` | `ListRef`: `iter()`, `len()`, `first()`, `get(i)` |
| `String`, `""` for C's NULL | `Option<&str>` |
| `i32` for a C enum, `0` for none | the enum, with no `Undefined` |
| `A_Const { val: Option<Val> }` | `AConst::val() -> Option<a_const::Val>` |
| `nodes()` | `NodeRef::descendants()` |

Two of these change behaviour slightly:

- `nodes()` skips some fields (the rows of a VALUES list, for one);
  `descendants()` walks every field, iteratively. The nine checks that
  search a subtree for something (a COLLATE, an aggregate outside a
  subquery, a reference to a CTE, to OLD or NEW, to the row of an UPDATE,
  a ROW argument, the column of a CHECK, a generated column's expression,
  the regclass and regtype constants of a stored expression) now also
  look in the fields that pg_query skipped.
- An empty string is not a NULL. Where the protobuf could not tell them
  apart, the port reads `unwrap_or_default()`, which keeps the old
  behaviour; where the difference matters it reads the `Option`, as
  `COPY ... TO ''` against `TO STDOUT` does.

## Trees the translator builds

A few statements are translated as a tree their text does not write: a
set-returning function in the select list moves into FROM, `EXISTS
(SELECT FROM t)` gets the select list `1`, SELECT INTO becomes CREATE
TABLE AS of its query without INTO, a SQL function's parameters become
casts of `$n` to their types and its result type loses its modifiers, and
an argument that needs one gets a cast. pg_query's trees are values,
which the translator cloned and changed. A parse here is an arena that
the translator only reads, so such a tree is built in a clone of the
arena (`Ast: Clone`), where the ids of the parse name the same nodes:

```rust
let mut tree = select.ast().clone();          // same ids, same nodes
let call = tree.alloc(pg_ast::RangeFunction { .. });
let mut statement = stored(&tree, select.id())?;
statement.from_clause = tree
    .lists_mut()
    .lappend(from, Some(call.node()))         // fails past 2^26 cells
    .map_err(list_too_long)?;
*tree.get_mut(select.id()) = statement;
let select = built(&tree, select.id())?;      // a View of the changed tree
```

A cast that combines an expression of one tree with a type of another
goes through `translate_cast(arg, type)`, which takes the two as separate
views. Whether a function's body already casts to its return type is
`pg_ast::walk::equal_exact`, which compares locations as protobuf's `==`
did.

## Text instead of deparse

turso-pg-parser has no deparser, and turso needs none. Each of the three
texts that the pg_query path deparsed is in the source:

- PREPARE's query: the statement's text after its first `AS` outside
  brackets (gram.y's `PrepareStmt`).
- A policy's condition: the text between the brackets of its `USING` or
  `WITH CHECK` clause, with the table cut off each column (and quotes
  added where the column's name is a reserved keyword).
- CREATE SCHEMA's elements: from one `CREATE` or `GRANT` outside brackets
  to the next, with the schema written before an unqualified name, at the
  location the tree gives for it.

The texts are what the user wrote, with its layout, where deparse wrote
pg_query's canonical form.

## Tokens

The scans use `pg_lexer::scan`: PostgreSQL's own tokens, with the
grammar's token codes and the keyword category of each. The codes are
named through `pg_grammar_tables::active::tok` (`tok::AS`, `tok::PARAM`,
...), the codes of the major the crates are built for. Unlike pg_query's
scanner it returns no comment tokens, so the filters that removed them
are gone.

## The depth limit

A tree is as deep as its input: `SELECT 1 + 1 + ... + 1` with 100,000
additions is 100,006 levels deep. The translator and a few helpers recurse
once per level, and tursopg runs each statement on a thread with a 2 MiB
stack. pg_query never gave them a deep tree, by accident: its protobuf
decoder takes at most 100 nested messages, so its parse failed on
`SELECT 1+(1+(...))` from 47 levels. A session reported 42601, and
`PostgresDialect::parse` fell back to the SQLite parser.

`parse` now refuses a tree deeper than `MAX_TREE_DEPTH` (100) with
PostgreSQL's error for a statement too deep to process, `54001` "stack
depth limit exceeded". A session reports it, and the dialect falls back
as before. `split_statements` walks no tree and keeps no limit. 100 keeps
the trees that pg_query could give: each level of a tree is at least one
nested protobuf message, and of the shapes measured the deepest tree
pg_query decoded is 97 levels (46 nested function calls, NOTs, ANDs,
coalesces or arrays). Measured in a debug build on x86_64 Linux, on a
2 MiB stack, without the limit:

| Statement | Deepest that `Connection::execute` runs | Tree depth |
|---|---|---|
| `1+(1+(...))` | 100 levels | 106 |
| `- - ... - abs(1)` | 99 levels | 106 |
| `abs(abs(...))` | 59 levels | 123 |
| `(SELECT (SELECT ...))` | 79 levels | 321 |
| `NOT NOT ...` | 181 levels | 367 |
| `1::int8::int8...` | 313 levels | 320 |

Nested arithmetic needs the most stack for each level: about 20 KiB in
the translator, 17 of it in the frames of `translate_a_expr` and
`translate_binary_expr`. The limit lets it reach 94 levels. Splitting the
large arms of those two functions into functions of their own, as
`translate_expr` was split, would leave more room.

On the pg_query path the translation was not what needed the most
stack. For 40 levels of arithmetic, pg_query's parse (with the decoding
of its protobuf and the drop of the tree) needs 1,520 KiB, as much as the
whole statement, and the translation alone 784 KiB. Here the parse needs
96 KiB at any depth, a refused 100,000-term chain included, and the
statement needs 864 KiB, the translation's peak.

Two shapes fail for reasons other than depth, on both paths alike.
`SELECT (true OR true OR ...)` is one `BoolExpr` with a list of
arguments, 7 levels deep. The translation turns it into a left-deep tree
of turso's AST, as deep as the list is long, and from about 21,700 terms
a 2 MiB stack overflows on that tree, at about 96 bytes a level. Nested
`CASE` takes time exponential in its depth after the translation, in the
engine: 16 levels take 3.3 s, 24 more than 300 s.

## Not ported

`get_tables`, `normalize` and `fingerprint` exist only on the pg_query
path. Nothing in turso calls them.

## Differences from the pg_query path

turso's suites give the same results on both paths (the crates' tests,
the integration tests and the conformance corpora, through the server and
embedded), except two gap tests of
`postgres/conformance/pg-sqltests/gaps/operators-functions.sqltest`,
which fail with the feature:

| Test | pg_query path, the recorded tursopg answer | pg_parser path | PostgreSQL |
|---|---|---|---|
| `nested-scalar-subqueries-16-deep`: `SELECT (SELECT ... 1)`, 16 levels | 42601, from a protobuf decoding error | `1`, so the runner reports "gap fixed" | `1` |
| `nested-scalar-subqueries-64-deep`: the same, 64 levels | 42601, from a protobuf decoding error | 54001 "stack depth limit exceeded": the tree is 261 levels deep | `1` |

Neither comes from a patch of libpg_query. prost refuses more than 100
nested protobuf messages, so pg_query fails from 16 nested subqueries on;
here they parse, and the depth limit lets up to 23 levels through.
PostgreSQL runs both statements: the tests' default blocks say so, and
the `postgres` backend checks them. A gap test records one tursopg
answer, and the runner cannot tell the two parsers apart, so the tests
keep the pg_query path's answers. Once turso parses with turso-pg-parser
by default, the first test loses its gap, and the second records 54001.

Outside the suites, a probe ran the statements below through `parse`
and the translator on each path, on a 2 MiB thread. pg_query's errors
carry no SQLSTATE, and a session derives one from the message: 42601 for
each of these but `CREATE ROLE none`. The last column is vanilla
PostgreSQL 18.7's parser (turso-pg-parser's oracle), which stops where
parse analysis starts.

| Statement | pg_query path | pg_parser path | PostgreSQL 18.7's parser |
|---|---|---|---|
| `SELECT $1abc`, `SELECT $1_000` | translated, as `$1 AS abc` (libpg_query's patch 09) | 42601 "trailing junk after parameter" | the same |
| `SELECT EXTRACT($1 FROM now())` | translated (patch 01) | 42601 syntax error | the same |
| `ALTER ROLE r PASSWORD $1`, `CREATE ROLE r ENCRYPTED PASSWORD $1` | parsed (patch 01), then 0A000 from the translator | 42601 syntax error | the same |
| `SET ROLE $1`, `SET SCHEMA $1`, `SET SESSION AUTHORIZATION $1`, `SET search_path = $1`, `SET TIME ZONE $1` | parsed (patch 01), then 0A000 "VARIABLE SET is not supported" | 42601 syntax error | the same |
| `count(*) OVER (ROWS BETWEEN 1 FOLLOWING AND CURRENT ROW)` | 42601 | 42P20 | 42P20 |
| `CREATE ASSERTION a CHECK (true)`, `SELECT UNIQUE (SELECT 1)` | 42601 | 0A000 "... is not yet implemented" | 0A000 |
| `U&'\D800'`, `LIMIT 1, 2`, `ALTER TABLE t SET SCHEMA $1`, `NOTIFY chan, $1` | 42601 | 42601 | 42601 |
| `CREATE ROLE none` | 42939 | 42939 | 42939 |
| `1+(1+(...))`, 47 to 94 levels | 42601, from protobuf decoding | translated | parsed (60 and 95 levels) |
| the same, 95 levels | 42601, from protobuf decoding | 54001 | parsed |
| `(SELECT (SELECT ...))`, 16 to 23 levels | 42601, from protobuf decoding | translated | parsed (16, 23, 24 and 64 levels) |
| the same, 24 levels and more | 42601, from protobuf decoding | 54001 | parsed |
| `1+1+...+1`, 1,000 and 100,000 terms | 42601, pg_query's "stack depth limit exceeded" | 54001 | parsed (1,000 terms) |

Every difference moves turso to PostgreSQL's answer. Users can notice
three kinds:

- Statements that only libpg_query's patches accept now fail with
  PostgreSQL's 42601. Two of them ran before: `$1abc` and
  `EXTRACT($1 FROM ...)`; the translator refused the others. The
  libpg_query in pg_query 18.1.0 has no patch 16 (its `NotifyStmt` has no
  `payload_param`), so `NOTIFY chan, $1` fails on both paths.
- An error that PostgreSQL's grammar raises with another code than 42601
  now carries that code (42P20, 0A000, ...), where the session derived
  42601 from pg_query's message.
- Statements nested deeper than pg_query could decode, up to a depth of
  100, now run, and a deeper one fails with 54001 instead of 42601.
  PostgreSQL's parser accepted every such statement the probe gave it
  (the 100,000-term chain was not tried), and PostgreSQL runs the gap
  tests' 64 nested subqueries.

## Cost

Measured with the feature off and on, on a shared 4-CPU machine:

- **Compile time**, `cargo build -p turso_pg_parser` from clean, one
  round each under a load average of 6 to 11, so the wall times are
  noisy:

  | Build | pg_query | pg_parser |
  |---|---|---|
  | dev, wall (CPU) | 118 s (184 s) | 73 s (97 s) |
  | release, wall (CPU) | 155 s (185 s) | 44 s (53 s) |

  The difference is pg_query's build script, which compiles libpg_query's
  C and runs bindgen. With `--no-default-features --features pg_parser`,
  the build needs no C compiler and no libclang.
- **Parse and translate time**, over the 24,547 statements of the
  conformance corpora (`pg-sqltests` and `testing/shared-sqltests`) that
  both paths parse and translate, in a release build pinned to one CPU:
  the median of 11 rounds, per statement, lowest and highest of three
  runs.

  | | pg_query | pg_parser |
  |---|---|---|
  | `parse` | 13.3-13.9 µs | 2.3-2.6 µs |
  | `parse` and `translate_with_prereqs` | 19.3-20.9 µs | 7.7-8.8 µs |

- **The translations** of those statements are equal on both paths but
  for three CREATE POLICY statements, whose stored condition is the
  user's text (`coalesce(id, 0) = 0 ... AND id != 3`) where pg_query's
  deparse wrote `COALESCE(id, 0) = 0 ... AND id <> 3` (see "Text instead
  of deparse").
