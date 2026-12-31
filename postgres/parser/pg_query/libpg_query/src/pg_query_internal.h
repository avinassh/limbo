#ifndef PG_QUERY_INTERNAL_H
#define PG_QUERY_INTERNAL_H

#include "postgres.h"
#include "utils/memutils.h"
#include "nodes/pg_list.h"

/*
 * Maximum protobuf message nesting depth for PL/pgSQL output and for
 * reading a tree back in the deparser.
 *
 * Every expression level costs two message levels (the Node wrapper plus the
 * node message itself), so this allows roughly 5,000 levels of nested
 * expressions (e.g. "a || b || c ..."), far more than upb's default of 100.
 *
 * This is only a sanity cap: what actually prevents stack overflows is the
 * stack depth limit (max_stack_depth, sized per call to the available stack),
 * which upb's encoder and decoder also check (see
 * vendor/upb/patches/0003-stack-depth-check.patch), just like our recursive
 * tree walkers do via check_stack_depth(). Depending on the available stack
 * and the stack used per level, that limit may be reached first.
 */
#define PG_QUERY_PROTOBUF_MAX_DEPTH 10000

/*
 * Turso: maximum protobuf message nesting depth of the SQL parse tree that
 * pg_query_nodes_to_protobuf writes. Rust code reads the tree with recursion:
 * the Prost decoder, the walks of the frontend, its copy to JSON, the drop of
 * the tree and the encoder of the deparser. The decoder, the walks and the
 * copy check the stack, but the drop and the encoder do not, so this limit
 * keeps them in a 2 MiB stack.
 * Statements up to this limit ran on 2 MiB threads of debug and release
 * builds without an overflow. A deeper tree fails with "parse tree is nested
 * too deeply to serialize to protobuf", which tursopg gives as SQLSTATE 54001.
 *
 * SQL_TREE_MAX_DEPTH in postgres/parser/depth.rs is the same limit: the Rust
 * decoder uses it as its recursion limit. A test of postgres/parser fails if
 * the two are not equal.
 */
#define PG_QUERY_SQL_ENCODE_MAX_DEPTH 4096

typedef struct
{
	List	   *tree;
	char	   *stderr_buffer;
	PgQueryError *error;
}			PgQueryInternalParsetreeAndError;

PgQueryInternalParsetreeAndError pg_query_raw_parse(const char *input, int parser_options);

void		pg_query_free_error(PgQueryError * error);

MemoryContext pg_query_enter_memory_context();
void		pg_query_exit_memory_context(MemoryContext ctx);

#endif
