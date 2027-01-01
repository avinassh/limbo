//! The stack on which the frontend reads what its catalog stores.
//!
//! The parser, the translator, the typer and the reader of `pg_node_tree` texts
//! check the stack, and they refuse a statement that needs more stack than the
//! thread has left. A stored definition, such as a policy, a DEFAULT, an index
//! or the body of a function, was accepted when a statement created it, on the
//! stack of that thread. If a later read of the stored text ran on the stack
//! of the thread that reads it, a database that one thread wrote would not open
//! on a thread with a smaller stack, or in a debug build, which takes more stack
//! for the same work. So each read of stored text runs on a thread of its own
//! with a stack of [`DEEP_STACK_BYTES`]. The check of a new definition, which
//! reads back its stored text, runs there too. Thus only the fixed limits of
//! the parser decide what the catalog can hold, and not the stack of a thread.
//! A new thread costs about 70 µs, and the open of a database reads each table
//! and each index. The text of a table, an index or a domain has only
//! expressions that PostgreSQL does not let hold a subquery, so the height
//! limit of the parser bounds the stack that its read needs. Such text is read
//! on the thread of the caller when that thread has enough stack
//! ([`read_stored_text`]). The condition of a policy and the body of a function
//! can hold queries, so their reads always run on the thread of their own, and a
//! load of the catalog reads all of them on one such thread.
//!
//! The reader runs on a new thread and not on a new stack of the same thread
//! (`stacker::grow`), because libpg_query computes its own stack limit from the
//! bounds of the thread's stack. On a stack that `stacker` allocates, it would
//! keep the limit of an earlier call.

/// The stack of the thread that reads stored text. A policy condition with 97
/// nested scalar subqueries, the deepest that the parser accepts, takes less
/// than 3 MiB in a debug build. libpg_query stops at 2 MiB of its own stack.
const DEEP_STACK_BYTES: usize = 16 << 20;

/// The name of the thread that [`on_deep_stack`] starts.
const DEEP_STACK_THREAD: &str = "tursopg-deep-stack";

/// Runs `work` on a thread with a stack of [`DEEP_STACK_BYTES`], or on this
/// thread when it is such a thread already. Fails when the system cannot start
/// the thread.
pub(crate) fn on_deep_stack<R: Send>(work: impl FnOnce() -> R + Send) -> std::io::Result<R> {
    if std::thread::current().name() == Some(DEEP_STACK_THREAD) {
        return Ok(work());
    }
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name(DEEP_STACK_THREAD.to_string())
            .stack_size(DEEP_STACK_BYTES)
            .spawn_scoped(scope, work)?;
        Ok(thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}

/// The stack that a read of the text of a table, an index or a domain needs on
/// the thread that reads it. libpg_query keeps 512 kB of the stack free, and an
/// expression at the height limit takes less than 640 KiB of the rest in a
/// debug build.
const STORED_TEXT_STACK: usize = 3 << 19;

/// Runs `read`, which reads the text of a table, an index or a domain, on this
/// thread when libpg_query can measure enough stack here, and otherwise with
/// [`read_on_deep_stack`]. The expressions of such text cannot hold a subquery,
/// so the height limit bounds the stack that `read` needs.
pub(crate) fn read_stored_text<R: Send>(
    read: impl FnOnce() -> turso_core::Result<R> + Send,
) -> turso_core::Result<R> {
    use turso_core::ast::stack;
    if !stack::on_pass_stack() && stack::has_left(STORED_TEXT_STACK) {
        return read();
    }
    read_on_deep_stack(read)
}

/// [`on_deep_stack`] for `work` that gives a result of the engine. Fails with
/// 53200 when the system cannot start the thread.
pub(crate) fn read_on_deep_stack<R: Send>(
    work: impl FnOnce() -> turso_core::Result<R> + Send,
) -> turso_core::Result<R> {
    on_deep_stack(work).unwrap_or_else(|error| {
        Err(crate::error::sqlstate_error(
            turso_pg_parser::errcodes::ERRCODE_OUT_OF_MEMORY,
            format!("could not start a thread to read a stored definition: {error}"),
            None,
        ))
    })
}
