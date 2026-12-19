//! The caps on one compile: steps, matrix combinations, invoke depth and
//! expansions, and source and IR sizes.

use serde::Serialize;

/// Hard cap on `invoke` nesting depth (ADR-0038 termination corollary). A chain
/// deeper than this is rejected at compile — real libraries nest 1–3 levels; the
/// cap is a backstop against pathological (or generated) recursion, alongside
/// cycle detection. A Step's `origin` chain has at most this many links;
/// `scarab_policy::run_create::MAX_ORIGIN` is this constant.
pub const MAX_INVOKE_DEPTH: usize = 8;

/// The most Steps and gates one Pipeline may compile to, after `invoke:`
/// inlining and matrix expansion. Twice `scarab_policy`'s per-Run caps (512
/// Steps and 32 gates), so every Run a `run.create` Policy can check compiles,
/// with room for Projects that store no Policy, where those caps are not
/// applied. The compile runs on the server for each webhook, and a few small
/// libraries that each invoke the next several times multiply: the compiler
/// stops as soon as a count passes this, instead of building the whole list.
pub const MAX_COMPILED_STEPS: usize = 1024;

/// The most combinations one `matrix:` may have before `exclude` removes
/// any. Kept combinations count against [`MAX_COMPILED_STEPS`]; this bounds
/// the work of building and filtering the rest.
pub const MAX_MATRIX_COMBINATIONS: usize = 65_536;

/// The most `exclude` predicates one `matrix:` may have.
pub const MAX_MATRIX_EXCLUDES: usize = 256;

/// The most checks of a combination against an `exclude` predicate one
/// compile may make: for each matrix, its combinations before `exclude`
/// times its predicates. A predicate is evaluated once per distinct value
/// of the dimensions it reads, so this bounds the evaluations too.
pub const MAX_MATRIX_EXCLUDE_CHECKS: usize = 1 << 18;

/// The most legs of matrix Steps one compile evaluates a `filter` condition
/// for, to refuse a filter over the legs that keeps none of them (ADR-0095
/// §1). Past it, filters are left to the Run: nothing is refused.
pub const MAX_FILTER_LEG_CHECKS: usize = 1 << 18;

/// The most combinations, before `exclude`, of all the matrices one
/// compile expands.
pub const MAX_MATRIX_COMBINATIONS_PER_COMPILE: usize = 1 << 20;

/// The diagnostic for a Pipeline over [`MAX_COMPILED_STEPS`].
pub(crate) fn too_many_steps(at: &str) -> String {
    format!(
        "{at}: the pipeline compiles to more than {MAX_COMPILED_STEPS} Steps and gates after \
         inlining `invoke:` steps and expanding matrices; the limit is {MAX_COMPILED_STEPS}"
    )
}

/// The largest Pipeline or library file the compiler reads, in bytes (1 MiB).
pub const MAX_SOURCE_BYTES: usize = 1 << 20;

/// The largest compiled Pipeline, as stored JSON, in bytes (16 MiB). A
/// Run stores its compiled Pipeline, and each Step stores its own launch
/// spec, scope included. A library's bound inputs are stored on every Step
/// it inlines, and a matrix copies a Step, so a small file can compile to a
/// large Pipeline: the compiler stops as soon as a list it builds passes
/// this, instead of building the whole Pipeline.
pub const MAX_COMPILED_IR_BYTES: usize = 16 << 20;

/// The diagnostic for a file over [`MAX_SOURCE_BYTES`].
pub(crate) fn source_too_large(what: &str, len: usize) -> String {
    format!(
        "{what} is {len} bytes; the limit is {MAX_SOURCE_BYTES} bytes (1 MiB) per Pipeline or \
         library file"
    )
}

/// The diagnostic for a Pipeline over [`MAX_COMPILED_IR_BYTES`].
pub(crate) fn ir_too_large(at: &str) -> String {
    format!(
        "{at}: the pipeline compiles to more than {MAX_COMPILED_IR_BYTES} bytes (16 MiB) after \
         inlining `invoke:` steps and expanding matrices; the limit is {MAX_COMPILED_IR_BYTES} \
         bytes. Each Step a library inlines stores the library's inputs, and each matrix leg \
         stores a copy of its Step"
    )
}

/// The length of `value` as JSON, or `None` when it is longer than `limit`:
/// serializing stops there, so the work is bounded by `limit`.
pub(crate) fn json_len(value: &impl Serialize, limit: usize) -> Option<usize> {
    struct Count {
        len: usize,
        limit: usize,
    }
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.len += buf.len();
            if self.len > self.limit {
                return Err(std::io::Error::other("over the limit"));
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count { len: 0, limit };
    serde_json::to_writer(&mut count, value)
        .ok()
        .map(|()| count.len)
}

/// The most `invoke:` steps one compile expands, at every depth, counting a
/// library each time it is invoked and counting invokes that fail or inline
/// nothing (a matrix whose `exclude` removes every combination). A Pipeline
/// under [`MAX_COMPILED_STEPS`] whose invokes each inline at least one Step
/// expands fewer: each such invoke is an ancestor of a compiled Step, and a
/// Step has at most [`MAX_INVOKE_DEPTH`] of them.
pub(crate) const MAX_INVOKE_EXPANSIONS: usize = MAX_INVOKE_DEPTH * MAX_COMPILED_STEPS;

/// The most problems `invoke:` inlining reports before the compiler stops.
pub(crate) const MAX_INLINE_DIAGNOSTICS: usize = 100;
