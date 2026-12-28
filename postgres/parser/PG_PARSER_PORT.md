# turso_pg_parser on turso-pg-parser

turso_pg_parser parses PostgreSQL with pg_query: libpg_query, a patched
copy of PostgreSQL's parser, whose trees reach Rust as protobuf. The
feature `pg_parser` parses with turso-pg-parser instead: a Rust port of
PostgreSQL's scanner and grammar, whose trees, statement boundaries and
errors are PostgreSQL's own (it compares them with vanilla PostgreSQL,
statement by statement). It prints trees with pg-deparse, its deparser,
where the pg_query path calls libpg_query's deparser. It builds one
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

The tests of these crates pass on both paths. Eight of them expect a
value that depends on the path: seven compare a printed text with a
string (see "Spelling"), and one runs sums up to the depth limit (see
"The depth limit"). A few tests of turso_pg_parser read what only the
pg_query path has, such as `get_tables` and `normalize` (see "Not
ported"), and run only without the feature.

turso-pg-parser's five crates (`pg-parser`, `pg-ast`, `pg-lexer`,
`pg-grammar-tables`, `pg-deparse`) have no dependencies outside the
repository. The root `Cargo.toml` names them as git dependencies on the
commit the port was tested against (`808b8b4a` of
https://github.com/avinassh/pg_parser); a release would name versions.

## Layout

lib.rs keeps every item that does not read a parse tree, and compiles the
rest only without the feature. The modules that read trees have a second
version under `pg_parser/`, with the same names, signatures and docs,
which the feature compiles in their place:

| pg_query path | pg_parser path |
|---|---|
| `lib.rs` (the items that read trees) | `pg_parser/lib.rs` |
| `translator.rs`, `translator/type_names.rs` | `pg_parser/translator.rs`, `pg_parser/translator/type_names.rs` |
| `cmdtag.rs`, `copy.rs`, `create_function.rs`, `names.rs`, `policy_condition.rs`, `prepared.rs`, `recursion.rs`, `stored_index.rs`, `stored_table.rs`, `type_name.rs`, `type_stmt.rs` | the same names under `pg_parser/` |

The commit series first copies each module unchanged, then ports it, so
each port reads as a diff against the code it ports. The translator's
tests (`translator/tests.rs`) run on both paths.

## Reading trees

The trees are read through `pg_ast::view`. Each accessor has the name
that pg_query.rs gives the field, so most of the port is mechanical:

| pg_query | pg_ast::view |
|---|---|
| `&Node`, then `node.node: Option<NodeEnum>` | `Option<NodeRef>` |
| a protobuf struct | `View<T>`, a node id and the arena |
| `Vec<Node>` | `ListRef`: `iter()`, `len()`, `first()`, `get(i)` |
| `String`, `""` for C's NULL | `Option<&str>` |
| `i32` for a C enum, `0` for none | the enum, with no `Undefined` |
| `A_Const { val: Option<Val> }` | `AConst::val() -> Option<a_const::Val>` |
| `nodes()` | `NodeRef::descendants()` |

The signatures between modules follow one rule: a function that took
`&X` takes `View<X>`, a function that took `&Node` takes `NodeRef`, and
`&[Node]` becomes `ListRef`.

Three of these change behavior:

- `nodes()` walks a subset of the fields, breadth first. It does not
  look into `A_Indirection`, `A_ArrayExpr`, `COLLATE`, window definitions
  or `FILTER`, for example. `descendants()` walks every field, depth
  first, without recursion. So the checks that search a subtree see
  more nodes: the column of a CHECK constraint (`CHECK (arr[1] > 0)` is
  named `t_arr_check`, as PostgreSQL names it, where the pg_query path
  gives `t_check`), references from LATERAL to the target of UPDATE,
  references to OLD and NEW, the checks of a generated column's
  expression, EXECUTE's arguments, and the type names, regclass and
  regtype constants and string arguments that lib.rs collects. When
  several nodes are wrong, the first error is the first node in
  depth-first order, which is the order of PostgreSQL's
  `transformExpr`. One check needed a change for this: in a generated
  column, `(k).a` names column a of table k, and the check of the
  expression took the `k` that it now sees for a column that does not
  exist. As PostgreSQL's `transformColumnRef` does, it now reads a name
  alone that is no column as the row of the table of that name.
- An empty string is not a NULL. Where the protobuf cannot tell them
  apart, the port reads `unwrap_or_default()`, which keeps the old
  behavior. Where the difference matters, it reads the `Option`: in
  `ALTER TYPE e RENAME VALUE '' TO 'x'`, the old label is empty, and in
  `ADD VALUE 'x'` there is none (see "Tokens").
- The enums are typed, so the internal errors for an enum value out of
  range are gone.

`recursion.rs` checks WITH RECURSIVE, with walkers that read every field
that holds nodes. The pg_query version walks the JSON of the query,
whose maps serde_json sorts by key (the build does not turn on its
`preserve_order` feature), so it reads the fields of a node in the order
of their names. The order decides the error of a query with two faults,
so the port reads the fields in the same order (`walk_order!`), and a
test checks the order against pg_ast's metadata.

## Trees the translator builds

A few statements are translated as a tree that their text does not
write:

- `CREATE TABLE` with a UNIQUE constraint on the columns of the PRIMARY
  KEY loses the constraint (`stored_table::merge_unique_with_primary_key`).
- `SELECT ... INTO t` is translated as `CREATE TABLE t AS` its query
  without INTO.
- A SELECT with an empty select list, as in `EXISTS (SELECT FROM t)`,
  gets the select list `1`.
- In a policy condition, `x IN (SELECT v)` becomes `x = (SELECT v)`
  (`policy_condition::applied_condition`), and the stored text of the
  condition names its columns without their table
  (`policy_condition::written_condition`).
- Each element of `CREATE SCHEMA` gets the new schema before each name
  that has no schema.

pg_query's trees are values, which the translator clones and changes.
A parse here is an arena that the translator only reads. So such a tree
is built in a clone of the arena (`Ast: Clone`), where the ids of the
parse name the same nodes:

```rust
let mut tree = select.ast().clone();          // same ids, same nodes
let one = tree.alloc(pg_ast::AConst { val: Some(Value::Integer(Integer { ival: 1 })), .. });
let target = tree.alloc(pg_ast::ResTarget { val: Some(one.node()), .. });
let target_list = tree.lists_mut().list_make(&[Some(target.node())]);
tree.get_mut(select.id()).target_list = target_list;
self.translate_select(built(&tree, select.id())?)  // a View of the changed tree
```

A clone copies the whole parse of the statement: its nodes, lists and
strings.


## Printing trees

turso prints a tree as SQL text in five places, and parses each text
again later. So the tree that a text gives is what counts, not its
spelling. The pg_query path prints with libpg_query's deparser. This path
prints with pg-deparse:

| place | what it prints | printed by |
|---|---|---|
| `policy_condition::deparse_expr` | the conditions of a policy, the CHECK and DEFAULT expressions of a domain, the arguments of EXECUTE | `pg_deparse::deparse_expr` |
| `prepared::try_extract_prepare` | the query of PREPARE, which EXECUTE parses again | `pg_deparse::deparse_stmt` |
| `translator.rs`, CREATE SCHEMA | each element, with the new schema before its names | `pg_deparse::deparse_stmt` |
| `stored_table::print_create_table` | the stored text of a table, after ALTER TABLE or a rename | `deparse_with_long_names` |
| `stored_index::print_index` | the stored text of an index, after a rename | `deparse_with_long_names` |

pg-deparse refuses only a tree that no parse builds, such as a tree with
a name too long for PostgreSQL to read back. Each place returns a
refusal as 0A000.
ALTER TABLE and the renames change a clone of the stored tree, as in
"Trees the translator builds", and print the clone.

### Spelling

A text of pg-deparse parses back to the tree that it was printed from,
with all fields but the locations the same
(`pg_ast::walk::equal_except_locations`). Its spelling is not
pg_query's:

| pg_query | pg-deparse | the tree is the same because |
|---|---|---|
| `id int`, `ts timestamp`, `7::bigint` | `id pg_catalog.int4`, `ts pg_catalog.timestamp`, `7::pg_catalog.int8` | gram.y writes the SQL names of built-in types as names in pg_catalog |
| `ON t USING btree (a)` | `ON t (a)` | gram.y uses btree when a statement names no access method |
| `(n, lower(t.n::text))` as index keys | `(n, (lower(t.n::text)))` | a function call and an expression in parentheses give the same index element |
| `true`, `current_user`, `user` | `TRUE`, `CURRENT_USER`, `USER` | they are keywords |
| `f("Foo" := $1)` | `f("Foo" => $1)` | both are a named argument; PostgreSQL's ruleutils.c writes `=>` |
| `FROM (SELECT ...) s` | `FROM (SELECT ...) AS s` | AS is optional before an alias |

So after its first ALTER TABLE, the stored text of
`CREATE TABLE t (id int)` is `CREATE TABLE t (id pg_catalog.int4, ...)`.
The stored texts are turso's own: they are kept behind a marker in the
engine's schema table, and the catalog functions, such as
`pg_get_indexdef`, print from turso's catalog. No test of the
conformance suites reads a stored text. Six tests of the crates compare
one with a string, and one compares the query of a PREPARE with a
string, so they write the spelling of the path that runs them
(`PRINTED_INT` and `PRINTED_NUMERIC` in `session.rs`, `access_method` in
`index_text.rs`, `arrow` in `parse_valid.rs`).

To compare the two deparsers, a scratch program parsed each `test` and
`setup` block of the conformance suites (`pg-sqltests` and
`shared-sqltests`: 356 files, 17,711 blocks) with both parsers. It
printed each tree that turso prints with both deparsers, and parsed each
text again with turso-pg-parser:

| what turso prints | trees | same text | other text |
|---|---:|---:|---:|
| CREATE TABLE | 7,169 | 1,884 | 5,285 |
| CREATE INDEX | 540 | 1 | 539 |
| a CHECK or DEFAULT of a domain | 380 | 373 | 7 |
| a condition of a policy | 343 | 152 | 191 |
| the query of PREPARE | 71 | 68 | 3 |
| an argument of EXECUTE | 56 | 55 | 1 |
| an element of CREATE SCHEMA | 6 | 2 | 4 |

Neither deparser refused a tree. Each of the 8,565 texts of each deparser
gave the tree that it was printed from. With one letter of each text
changed, no text gave its tree, so the check sees a difference.

### Long names

turso names the tables and indexes of a schema with engine names, such as
`__turso_ns2200_t`. An engine name can be longer than 63 bytes,
PostgreSQL's limit for a name. The parse truncates a name to 63 bytes, as
PostgreSQL does, and the parse functions of the stored texts put the
whole name back (`restore_engine_name`, `parse_stored_index`).
pg_query's deparser prints a long name whole. pg-deparse refuses it,
because PostgreSQL would truncate it when it reads the text, so the text
would not give the same tree. So `stored_table::deparse_with_long_names`
prints a clone of the tree in which each long name is a short
placeholder, and then writes each name over its placeholder:

```
tree     CREATE TABLE __turso_ns2200_<70 more bytes> (a pg_catalog.int4)
clone    CREATE TABLE turso_long_name_0_0 (a pg_catalog.int4)   -> pg-deparse
result   CREATE TABLE __turso_ns2200_<70 more bytes> (a pg_catalog.int4)
```

It replaces each name of a table (`RangeVar.relname`) or of an index
(`IndexStmt.idxname`) of 64 bytes or more. No string of the tree and no
part of the source holds the prefix of the placeholders, and the numbers
have the same width, so no placeholder holds another. Each placeholder
must be in the printed text as many times as its name is in the tree,
else the print is an internal error. A name goes in quoted where it must
be (`quote_identifier`).

## Tokens

The scans use `pg_lexer::scan`: PostgreSQL's own tokens, with the
grammar's token codes and the keyword category of each. The codes are
named through `pg_grammar_tables::active::tok` (`tok::ON`, `tok::SCONST`,
...), the codes of the major the crates are built for. Unlike pg_query's
scanner it returns no comment tokens, so the filters that removed them
are gone.

One scan did not remove them. turso keeps the text of an index with an
expression, a COLLATE or a predicate, with the engine names written over
the names of the statement (`stored_index::name_stored_index`). It takes
the token before ON as the name of the index, and with pg_query's
scanner, that token in `CREATE INDEX i /* c */ ON t ((a + 1))` is the
comment. So on the pg_query path, the text is `CREATE INDEX i
__turso_ns2200_i ON __turso_ns2200_t ((a + 1))`, which does not parse,
and the CREATE INDEX fails with a syntax error. This path stores
`CREATE INDEX __turso_ns2200_i /* c */ ON __turso_ns2200_t ((a + 1))`.

`ALTER TYPE ... ADD VALUE` and `RENAME VALUE` are read from the tree, not
from the tokens: pg_query's protobuf gives `""` for both a NULL and an
empty label, so the pg_query version scanned the statement for RENAME
VALUE, BEFORE and AFTER.

## The depth limit

turso-pg-parser parses each statement that PostgreSQL parses. Like
Bison's, its parser keeps its stack on the heap, with PostgreSQL's limit
of 10,000 states. But turso's translator and several helpers recurse once
for each level of a tree, and tursopg runs each statement on a thread
with a 2 MiB stack. On the pg_query path, prost's decoder sets the limit:
it takes at most 100 nested messages, two for each level of the tree,
and the pg_query path returns 0A000 for a tree that it refuses.

So `parse` refuses a tree deeper than 100 levels (`MAX_TREE_DEPTH`), as
`ParseOutput::max_depth` counts them (nodes and non-empty lists), with
the same 0A000 error. The comment on `MAX_TREE_DEPTH` gives, for several
forms, the depth at which pg_query starts to fail. Of these forms, the
deepest tree that it takes is 97 levels deep, so the limit keeps each
tree of these forms that pg_query takes. The deepest statement of each
form below that the limit lets through runs correctly on a debug build of
tursopg, on its 2 MiB stack (a scratch .sqltest file, not in the branch).
The pg_query path refuses each of them:

| statement | nesting | tree depth | pg_query path | pg_parser path |
|---|---:|---:|---|---|
| `SELECT 1+(1+(...))` | 94 | 100 | 0A000 | 95 |
| `SELECT - - ... abs(1)` | 93 | 100 | 0A000 | -1 |
| `SELECT abs(abs(...))` | 47 | 99 | 0A000 | 1 |
| `SELECT NOT NOT ... true` | 47 | 99 | 0A000 | f |
| `SELECT 1::int8::int8...` | 93 | 100 | 0A000 | 1 |
| `SELECT (SELECT (...))` | 23 | 97 | 0A000 | 1 |

Of the 55,401 statements of the conformance suites, the pg_parser path
parses each statement that the pg_query path parses, and two more: 47
nested additions and 16 nested scalar subqueries, which prost refuses.

`nested_arithmetic_up_to_the_depth_limit_runs_on_a_2_mib_stack`
(`postgres/tests`) runs `1+(1+(...))` at each depth that the parser
reads, and three more, on a 2 MiB stack: 1 to 46 give a result on the
pg_query path, and 1 to 94 on the pg_parser path. The three deeper sums
give 0A000.

## Not ported

`get_tables`, `normalize` and `fingerprint` exist only on the pg_query
path. Nothing in turso calls them.

## Differences from the pg_query path

The conformance suites have 17,420 tests, which `run` runs on tursopg
and `run-embedded` runs in the process. On both, the pg_query path passes
17,419 tests and skips one. The pg_parser path skips the same test and
passes each other test but two compat-gap tests:
`a-sum-nested-47-deep` (gaps/errors.sqltest) and
`nested-scalar-subqueries-16-deep` (gaps/operators-functions.sqltest).
PostgreSQL parses their statements and prost refuses them, so the tests
expect 0A000 from tursopg. This path returns PostgreSQL's results, 48
and 1. A .sqltest file can skip a test for a backend, not for a cargo
feature, so the tests keep the expectation of the default path. The
compat-gap report of the suites (1,293 gaps) is the same on both paths.

The other differences come from the walk of every field (see "Reading
trees") and from the scans. No test of the suites shows them. A scratch
.sqltest file (not in the branch) gives these results. The PostgreSQL
column gives the results of PostgreSQL 16:

| statements | PostgreSQL | pg_query path | pg_parser path |
|---|---|---|---|
| `CREATE TABLE t (arr int[], CHECK (arr[1] > 0))`, then `ALTER TABLE t ADD CHECK (arr[2] > 0)` | `t_arr_check`, `t_arr_check1` | `t_check`, `t_check1` | `t_arr_check`, `t_arr_check1` |
| `PREPARE p(int[]) AS SELECT $1`, then `EXECUTE p(ARRAY[(SELECT 1)])` | 0A000, cannot use subquery in EXECUTE parameter | runs it | the same as PostgreSQL |
| `CREATE INDEX i /* c */ ON ti ((a + 1))`, then `ALTER TABLE ti RENAME TO ti2` | renames | syntax error at CREATE INDEX (see "Tokens") | renames |
| `CREATE TABLE k2 (a int, b boolean GENERATED ALWAYS AS (k2 IS NOT NULL) STORED)` | 42P17, cannot use whole-row variable in column generation expression | 42703, column "k2" does not exist | 0A000, a reference to the row of table "k2" in a stored expression is not supported |
| `CREATE TABLE k (a int, b int GENERATED ALWAYS AS ((k).a + 1) STORED)` | takes it | 0A000, a reference to the row of table "k" in a stored expression is not supported | the same as the pg_query path |

The 0A000 for the row of a table comes from the frontend
(`refuse_row_in_stored_expression`), on both paths: the engine stores
the text of the expression, not a tree. On the pg_query path, the check
of the expression refuses `k2` alone as a column before the frontend
sees it.

## Cost

A scratch program (not in the branch) times `parse`, and `parse` with
`translate_with_prereqs`, over the statements of the conformance suites
that both paths translate. It links `turso_pg_parser` and nothing else of
turso. It is built twice, in release mode, once with each path:

| time for each statement | pg_query path | pg_parser path |
|---|---:|---:|
| `parse` | 7.4 to 7.8 µs | 1.6 µs |
| `parse` and `translate_with_prereqs` | 9.4 to 10.0 µs | 3.5 µs |

Each figure is the median of 11 rounds over the 48,615 statements,
divided by the number of statements, from two runs of each build on a
machine with 4 CPUs. So `parse` takes about a fifth of the time, and
`parse` with the translation about a third. The translation alone takes
about 2 µs on both paths.

Its release build is 10.3 MB on the pg_query path and 4.9 MB on the
pg_parser path. Both builds also link pg-parser, which cuts the files
into statements, so the difference is less than what libpg_query and
prost add.

The crates' feature `pg_parser` keeps `pg_query` on, so the build still
compiles libpg_query, which needs a C compiler and libclang. Only
`turso_pg_parser` alone builds without it (`--no-default-features`).

## Keeping the port up to date

The port keeps two copies of each module that reads trees. Each change
upstream makes to one of them must be made again in the other copy.
Between the base of an earlier port (1fcf62e9e, 2026-12-20) and the base
of this one (310a781e5, 2026-12-28), 30 upstream commits changed the 14
files by 5,369 added and 8,248 removed lines, 9,127 of them in
translator.rs. To move the earlier port to the new base, a three-way
merge of translator.rs left 168 conflicts, and 36 functions that
upstream rewrote or added were ported again from upstream. The four
modules that upstream added since (recursion, stored_index, stored_table,
type_stmt) were ported from the start.

An alternative keeps one copy: a converter, generated from the node
definitions, from pg_ast's trees to pg_query's protobuf structs. Then
the modules stay as they are, and only `parse` changes. Its costs:

- The parse is turso-pg-parser's, but each parse also allocates a
  protobuf tree, one value for each node, as prost's decoder does now.
- Deparse still needs libpg_query's C deparser, which reads protobuf.
  Without the C, deparse needs a second converter, back to pg_ast, and
  pg-deparse.
- The trees are recursive values again, as deep as the statement. The
  depth limit of 100 keeps them shallow enough for the translator and
  for their drop.
- The fields where pg_query's trees are not PostgreSQL's (an empty string
  for NULL, `0` for an enum with no value, the fields of libpg_query's
  patches) need rules in the converter.
