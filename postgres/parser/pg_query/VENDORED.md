# Vendored pg_query

This directory is a copy of the Rust crate pg_query 18.1.0 and of the C library
libpg_query that it contains. The copy is the module `pg_query` of the crate
`turso_pg_parser`. The PostgreSQL frontend uses it to parse SQL and PL/pgSQL.
The copy is here for two reasons:

- crates.io has no release of pg_query with `parse_plpgsql_protobuf`, which gives
  the parse tree of a PL/pgSQL function as Protobuf messages.
- The grammar of libpg_query must accept the same SQL as the grammar of
  PostgreSQL. The patches of libpg_query that accept more SQL are removed here.

The copy is a module and not a crate, so that `turso_pg_parser` can be
published alone. A crate on crates.io can only depend on crates that are on
crates.io too.

The copy keeps the upstream code where possible:

- `#[rustfmt::skip]` on the module keeps the upstream format.
- clippy allows the lints that the upstream code breaks. The list of these lints
  is on the module, in `postgres/parser/lib.rs`.
- `.gitattributes` marks the files as vendored, so GitHub hides their diff.

## Sources

| Files | Source |
| --- | --- |
| The Rust files of this directory, and `postgres/parser/build.rs` | `src/*.rs` and `build.rs` of [tursodatabase/pg_query.rs](https://github.com/tursodatabase/pg_query.rs) at commit `aeb4756c306ac644df0852dcdaf76ad41ead9b97`. This fork of pganalyze/pg_query.rs adds `parse_plpgsql_protobuf`. |
| `libpg_query/` | [pganalyze/libpg_query](https://github.com/pganalyze/libpg_query) at commit `c55d8c6b46520f360c8af3d134585428fb0a5434` (branch `18-latest`), with the sources of PostgreSQL 18.7. |

The other files of pg_query are not copied:

- `turso_pg_parser` has the dependencies of `Cargo.toml`.
- `licenses/pg_query-mit-license.md` is `LICENSE`.
- This file replaces `README.md` as the documentation of the module.
- `rustfmt.toml` has no use, because rustfmt does not format the copy.
- The tests and the benchmarks are not copied.

The PostgreSQL version is the version in `postgres/version`. A test in
`postgres/parser` fails when the two versions are different.

## Changes from the sources

- `src/lib.rs` is `mod.rs`. Its documentation points to this file, in place of
  the README of pg_query.
- The other Rust files refer to the module with `super::`, in place of
  `crate::`.
- Each example in the documentation starts with the hidden line
  `# use turso_pg_parser::pg_query;`. Thus the examples run as doctests of
  `turso_pg_parser`.
- The copy uses the versions of `itertools`, `serde`, `serde_json` and
  `thiserror` of the workspace: itertools 0.14 in place of 0.10, and thiserror 2
  in place of 1.
- The copy uses a fork of Prost 0.13.5, from the git repository
  avinassh/prost (see `postgres/parser/Cargo.toml`), in place of Prost 0.13.5
  of crates.io. The fork lets a decode call give its own recursion limit and
  check the stack that is left. `query.rs` (in `parse_inner` and
  `parse_plpgsql_protobuf`) calls `crate::depth::decode` in place of `decode`,
  which decodes with `crate::depth::decode_options()` on the stack of the passes
  after the parser. `query.rs` (in `scan`) and `summary.rs` (in `summary`) call
  `decode_with_options` with `crate::depth::decode_options()`. A deep parse tree
  then fails with a depth error, and does not overflow the stack. The messages
  and the wire format do not change, so `protobuf.rs` is the same. crates.io
  does not accept a crate with a git dependency, so `turso_pg_parser` cannot be
  published while it uses the fork.
- `build.rs` is in `postgres/parser`, the directory of the crate, and rustfmt
  formats it. It finds libpg_query in `pg_query/libpg_query`, and it has no
  lines for the `clippy` feature of pg_query.
- `build.rs` writes `protobuf.rs` again only when the environment variable
  `REGENERATE_PROTOBUF` is set. In pg_query, it also does this each time
  `protoc` is installed. `protobuf.rs` is in git here, so a build must not
  change it.
- `libpg_query/src/pg_query_internal.h` adds `PG_QUERY_SQL_ENCODE_MAX_DEPTH`,
  a limit of 4096 messages for the parse tree of a SQL statement.
  `pg_query_nodes_to_protobuf` in `pg_query_outfuncs_protobuf.c` uses it in
  place of `PG_QUERY_PROTOBUF_MAX_DEPTH` (10,000), so a deeper tree fails in C
  before Rust reads it. `SQL_TREE_MAX_DEPTH` in `postgres/parser/depth.rs` must
  have the same value, and a test there fails if the change is lost. The
  PL/pgSQL encoder and the decoder of the deparser keep the limit of 10,000.
  Keep this change when copying `src/` again.
- `libpg_query/src/pg_query.c`: `set_max_stack_depth` uses half of the stack
  that is left as the limit when less than 612 kB is left. libpg_query keeps
  the default limit of 100 kB then, which can be more than the stack has, so a
  deep statement on a thread with a small stack overflowed the stack in C. Keep
  this change when copying `src/` again.
- `libpg_query/src/pg_query_readfuncs_protobuf.c`: `pg_query_protobuf_to_nodes`
  calls `upb_Decode` itself, in place of `pg_query_ParseResult_parse_ex`, to
  keep the status. When the depth limit or the stack check stops the decode, it
  gives the error of `check_stack_depth()`, "stack depth limit exceeded"
  (SQLSTATE 54001), in place of "could not parse protobuf". Keep this change
  when copying `src/` again.
- `libpg_query/Makefile`: PostgreSQL 18.7 instead of 18.6, and the patch list
  below.
- The patches of libpg_query that are not applied:
  - `01_parser_additional_param_ref_support`: it accepts a parameter in more
    places, for example `SELECT DATE $1`.
  - `09_allow_param_junk`: it accepts junk after a parameter, for example
    `SELECT $1abc`.

  PostgreSQL refuses these statements with a syntax error, and tursopg must
  give the same error. libpg_query adds patch 01 to parse normalized queries,
  in which a parameter replaces each constant. tursopg does not parse such
  queries.
- `16_notify_payload_param` is replaced by
  `libpg_query/patches/16_notify_payload_param_node.patch`. The patch of
  libpg_query accepts `NOTIFY ch, $1`, but PostgreSQL refuses it with a syntax
  error. The new patch keeps only the field `payload_param` of `NotifyStmt`.
  Thus the Protobuf schema and `protobuf.rs` keep this field, but the grammar
  never sets it.
- `libpg_query/protobuf/pg_query.upb.h`: PostgreSQL 18.7 adds the value
  `WCO_VIEW_CONFLICT_CHECK` to `WCOKind`. The value is added to this file by
  hand, because the generator of this file needs protoc 36.2 with the upb
  plugin. The value is in `pg_query.proto` and in `protobuf.rs` too. To write
  `protobuf.rs` again from `pg_query.proto`, build `turso_pg_parser` with
  `protoc` installed and `REGENERATE_PROTOBUF=1`.

## How to update the Rust files

Copy `src/*.rs` of pg_query into this directory, and rename `lib.rs` to
`mod.rs`. Copy `build.rs` of pg_query to `postgres/parser/build.rs`. Then make
the changes of the list above again. If clippy reports another lint in the
copy, add the lint to the list on the module.

## How to make the files of `libpg_query/` again

1. Clone pganalyze/libpg_query and check out the commit above.
2. Copy `libpg_query/Makefile` and `libpg_query/patches/` from this directory
   into the clone.
3. In the clone, run `make extract_source`. This downloads PostgreSQL from
   ftp.postgresql.org, applies the patches, runs Bison and flex, and copies the
   sources that libpg_query needs into `src/postgres/`.
4. Copy `src/`, `pg_query.h`, `pg_query_scan_tokens.h` and
   `protobuf/pg_query.proto` from the clone into `libpg_query/`.

libpg_query does step 3 on macOS. On Linux, step 3 needs these changes:

- Set `LIBCLANG` in the Makefile to the path of `libclang.so`.
- In `scripts/extract_source.rb`, replace the include path that `xcrun` gives
  with `/usr/include`.
- Install the Ruby gem `ffi-clang` version 0.14.0. Later versions changed the
  arguments of `Index.new`.

A Linux run gives other contents for some files than a macOS run: the files
that depend on the platform, such as `pg_config.h`, and the output of Bison and
flex. The files here keep the macOS contents of libpg_query, and add only the
changes of this copy. They were made on Linux as follows:

1. Do step 3 two times: one time with the Makefile of libpg_query (PostgreSQL
   18.6), and one time with the Makefile of this directory.
2. Start from the `src/` directory of libpg_query at the commit above.
3. For each file that is different between the two runs, apply the difference
   to the file of libpg_query with `git merge-file`.
4. Take `src/postgres/src_backend_parser_gram.c` and
   `src/postgres/include/gram.h` from the second run, because the grammar
   changed and the output of two Bison versions cannot be merged. Bison 3.8.2
   made these files. PostgreSQL supports this Bison version.

Do not take `src/postgres/src_backend_parser_scan.c` from a Linux run: merge it
as in step 3. `src/pg_query_scan.c` has a copy of the scanner state of flex,
and reads the length of the token from it. In this copy, the length is a
`size_t`, as in the flex that libpg_query uses. flex 2.6.4 on Linux makes the
length an `int`, so with its scanner `pg_query::scan` gives incorrect token
ends.
