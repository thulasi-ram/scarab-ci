//! CEL (Common Expression Language) binding for the pipeline DSL.
//!
//! CEL is the single expression language for `when:` guards, `${{ … }}` string
//! interpolation, and matrix predicates (ADR-0009). It is **total** (always
//! terminates), typed, and sandboxed — the deliberate antidote to GHA's
//! `${{ }}` Turing-tarpit. The evaluator (`cel`) is pure
//! computation — no I/O, no clock, no RNG — so it lives directly in this pure
//! crate, no port/adapter ceremony (ADR-0031).
//!
//! Expressions evaluate against a **JSON object context**: each top-level key
//! becomes a CEL variable (e.g. `{ "event": {…}, "matrix": {…} }` → `event`,
//! `matrix`). Bad expressions are caught at **submit time** by [`check`], never
//! mid-run.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cel::common::ast::{operators, EntryExpr, Expr, IdedExpr, LiteralValue};
use cel::common::types::{CelString, LIST_TYPE, STRING_TYPE};
use cel::common::value::CowVal;
use cel::{Context, Deadline, Env, ExecutionError, Program, RuntimeOptions};

use crate::PipelineError;

/// The longest CEL expression accepted, in bytes. The same cap ADR-0075 sets
/// for policy rules. Applies to each `when:`, each matrix `exclude`, each
/// parameter `validate`, and each `${{ … }}` on its own.
pub const MAX_EXPRESSION_BYTES: usize = 4096;

/// The deepest bracket nesting (`(`, `[`, `{` combined) accepted in a CEL
/// expression. Brackets inside string literals and `//` comments do not count.
pub const MAX_EXPRESSION_NESTING: usize = 64;

/// The most loop iterations one evaluation may run: every element `all`,
/// `exists`, `exists_one`, `map` and `filter` visit counts, nested and
/// sibling loops together. CEL always terminates, but a loop nested in a loop
/// over a large list (a Result holds up to 64 KiB) can run for minutes, and
/// the server waits on each evaluation. An evaluation over the limit fails
/// with the reason, as any other evaluation error does.
pub const MAX_ITERATIONS: u64 = 100_000;

/// The longest one evaluation may run. The iteration limit bounds how many
/// loop bodies run; this bounds what one body costs, such as a body that
/// concatenates a large list on every iteration. It is checked before each
/// iteration. An expression over a pipeline's inputs runs in microseconds.
pub const MAX_EVALUATION_TIME: Duration = Duration::from_millis(250);

/// The most values a result may hold: each list item, map entry and scalar
/// counts one. Lists share their items, so `l.map(x, l)` over a 30,000-item
/// list is cheap to build and holds 900 million values once written out as
/// JSON. A result is counted before it is converted.
pub const MAX_RESULT_VALUES: usize = 100_000;

/// The most bytes of text (strings, bytes and map keys) a result may hold.
pub const MAX_RESULT_BYTES: usize = 1 << 20;

/// Stack size of the thread that parses and evaluates CEL.
///
/// The parser (antlr4rust) and the evaluator recurse once per
/// nesting level *and* once per link of a left-recursive chain (`1+1+1…`,
/// `a.b.b…`, `l[0][0]…`). A stack overflow aborts the whole process, and
/// `catch_unwind` cannot stop it, so an expression a repository author wrote
/// could take down the control plane. The caps above bound the depth; this
/// stack holds the deepest expression they allow. Measured worst case for a
/// 4 KiB expression (a 2,048-link `1+1+…` chain, parse + evaluate + drop):
/// about 1.3 MiB in release and about 70 MiB in an unoptimised (debug) build,
/// where the antlr parser's frames are much larger (a 64-deep `((…))` alone
/// takes about 9 MiB there). A tokio worker thread has 2 MiB: release would
/// leave little room for the caller's frames, and debug does not fit. The
/// stack is reserved address space; only the pages an expression touches are
/// committed. Measured cost of the extra thread: about 57 µs per call in
/// release on an M-series Mac (69 µs against 12 µs inline for a two-clause
/// guard), which is small next to the Postgres writes around each caller.
/// These figures were measured on `cel-interpreter` 0.10; the limit tests
/// below run every worst-case shape on `cel` 0.16 under this stack.
/// `scarab-policy` parses and evaluates Policy rules under the same stack.
pub const CEL_STACK_BYTES: usize = if cfg!(debug_assertions) {
    256 << 20
} else {
    64 << 20
};

/// The expression as quoted in an error: whole when short, else its start.
pub(crate) fn shown(expr: &str) -> String {
    const MAX: usize = 80;
    if expr.len() <= MAX {
        return expr.to_string();
    }
    let mut end = MAX;
    while !expr.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &expr[..end])
}

/// Reject an expression the parser could not handle safely, before parsing
/// it: longer than [`MAX_EXPRESSION_BYTES`], or with brackets nested deeper
/// than [`MAX_EXPRESSION_NESTING`].
fn check_limits(expr: &str) -> Result<(), PipelineError> {
    if expr.len() > MAX_EXPRESSION_BYTES {
        return Err(PipelineError::Cel(format!(
            "`{}`: expression is {} bytes; the limit is {MAX_EXPRESSION_BYTES} bytes",
            shown(expr),
            expr.len()
        )));
    }
    let depth = max_nesting(expr);
    if depth > MAX_EXPRESSION_NESTING {
        return Err(PipelineError::Cel(format!(
            "`{}`: brackets nest {depth} deep; the limit is {MAX_EXPRESSION_NESTING}",
            shown(expr)
        )));
    }
    Ok(())
}

/// The deepest `(` / `[` / `{` nesting in `expr`, skipping string and bytes
/// literals (CEL's `'…'`, `"…"`, triple-quoted, and `r`/`b`-prefixed forms)
/// and `//` comments, which is where the parser does not see brackets either.
/// `scarab-policy` applies the same pre-check to Policy rules.
pub fn max_nesting(expr: &str) -> usize {
    let b = expr.as_bytes();
    let (mut i, mut depth, mut max) = (0, 0usize, 0usize);
    while i < b.len() {
        match b[i] {
            b'(' | b'[' | b'{' => {
                depth += 1;
                max = max.max(depth);
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            q @ (b'\'' | b'"') => i = skip_string(b, i, q),
            _ => i += 1,
        }
    }
    max
}

/// Given `b[open]` is a quote `q`, return the index just past the literal it
/// opens (or `b.len()` if it is unterminated). Follows the CEL lexer: a raw
/// literal (`r`/`R` prefix, possibly with `b`/`B`) has no escapes; a
/// single-quoted literal ends at a newline; a triple-quoted one spans lines.
fn skip_string(b: &[u8], open: usize, q: u8) -> usize {
    // The prefix letters directly before the quote, if they are not the tail
    // of a longer identifier (`bar'x'` is the identifier `bar` then `'x'`).
    let mut p = open;
    while p > 0 && open - p < 2 && matches!(b[p - 1], b'r' | b'R' | b'b' | b'B') {
        p -= 1;
    }
    let prefix_ok = p == 0 || !(b[p - 1].is_ascii_alphanumeric() || b[p - 1] == b'_');
    let raw = prefix_ok && b[p..open].iter().any(|c| matches!(c, b'r' | b'R'));
    let triple = b.get(open + 1) == Some(&q) && b.get(open + 2) == Some(&q);
    let mut i = open + if triple { 3 } else { 1 };
    while i < b.len() {
        let c = b[i];
        if c == b'\\' && !raw {
            i += 2;
        } else if c == q && (!triple || (b.get(i + 1) == Some(&q) && b.get(i + 2) == Some(&q))) {
            return i + if triple { 3 } else { 1 };
        } else if !triple && (c == b'\n' || c == b'\r') {
            return i;
        } else {
            i += 1;
        }
    }
    b.len()
}

/// Compile `expr` and run `f` on the result, on a thread whose stack holds
/// the deepest expression the limits allow (see [`CEL_STACK_BYTES`]). The
/// program is also dropped there: dropping its tree recurses too.
///
/// It also contains any panic in the parser. `cel-parser` 0.10 (antlr4rust
/// 0.3.0-rc2) reached an `unreachable!()` on some malformed inputs, e.g. a
/// trailing binary operator (`1 +`), instead of returning a `ParseError`.
/// `cel` 0.16 (antlr4rust 0.6) returns an error for every malformed input we
/// have tried, `1 +` included, but the parser is still generated code over a
/// third-party runtime. A malformed *user* pipeline must be a submit-time
/// validation error, never a control-plane crash, so a panic on the CEL thread
/// becomes [`PipelineError::Cel`].
fn with_program<T: Send>(
    expr: &str,
    f: impl FnOnce(&Program) -> Result<T, PipelineError> + Send,
) -> Result<T, PipelineError> {
    check_limits(expr)?;
    let run = || {
        let program = Program::compile(expr)
            .map_err(|e| PipelineError::Cel(format!("`{}`: {e}", shown(expr))))?;
        f(&program)
    };
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("scarab-cel".into())
            .stack_size(CEL_STACK_BYTES)
            .spawn_scoped(scope, run)
            .map_err(|e| {
                PipelineError::Cel(format!(
                    "`{}`: cannot start the CEL thread: {e}",
                    shown(expr)
                ))
            })?;
        handle.join().unwrap_or_else(|_| {
            Err(PipelineError::Cel(format!(
                "`{}`: malformed expression",
                shown(expr)
            )))
        })
    })
}

/// The functions an expression may call: CEL's standard library, plus
/// `<list>.join()` and `<list>.join(<separator>)`, which join a list of
/// strings into one (as cel-go's strings extension does). A Step reads every
/// instance of a matrix Step as a list, and an environment variable takes
/// text, so a template joins it. Built once.
fn env() -> Arc<Env> {
    static ENV: OnceLock<Arc<Env>> = OnceLock::new();
    ENV.get_or_init(|| {
        let mut env = Env::stdlib();
        env.set_options(RuntimeOptions::default().with_max_iterations(MAX_ITERATIONS));
        // Neither overload is in the standard library, so neither fails.
        let _ = env.add_member_overload("join", "list.join()", LIST_TYPE, vec![], join);
        let _ = env.add_member_overload(
            "join",
            "list.join(string)",
            LIST_TYPE,
            vec![STRING_TYPE],
            join,
        );
        Arc::new(env)
    })
    .clone()
}

/// `list.join()` and `list.join(separator)`: the list's strings, in order,
/// with the separator between each. A list holding anything but strings is
/// an error.
fn join<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let not_text = |what: &str| ExecutionError::function_error("join", what);
    let (list, sep) = match args.as_slice() {
        [list] => (list, ""),
        [list, sep] => (
            list,
            sep.downcast_ref::<CelString>()
                .ok_or_else(|| not_text("the separator is not a string"))?
                .inner(),
        ),
        _ => return Err(ExecutionError::invalid_argument_count(2, args.len())),
    };
    let items = list
        .as_iterable()
        .ok_or_else(|| not_text("join is called on a list"))?;
    let mut items = items.iter();
    let mut parts: Vec<&str> = Vec::new();
    while let Some(item) = items.next() {
        parts.push(
            item.downcast_ref::<CelString>()
                .ok_or_else(|| not_text("the list holds a value that is not a string"))?
                .inner(),
        );
    }
    Ok(CowVal::owned(CelString::from(parts.join(sep))))
}

/// Parse-check a CEL expression without evaluating it. Used at submit time so a
/// malformed `when:` / interpolation is rejected before a Run ever starts.
pub fn check(expr: &str) -> Result<(), PipelineError> {
    with_program(expr, |_| Ok(()))
}

/// [`check`] for a condition (a `when:`, `approve_when` or `skip_when`),
/// which is a CEL expression and never rendered: a `${{ … }}` in it would
/// stay as written, so `'${{ inputs.x }}' != ''` would compare its own text
/// and always hold. Such a condition is refused.
pub fn check_condition(expr: &str) -> Result<(), PipelineError> {
    if let Some(start) = expr.find("${{") {
        let inner = expr[start + 3..]
            .split("}}")
            .next()
            .map(str::trim)
            .filter(|i| !i.is_empty())
            .unwrap_or("…");
        return Err(PipelineError::Cel(format!(
            "`{expr}` holds `${{{{`; a condition is CEL and is not rendered, so write \
             `{inner}` without `${{{{ }}}}`"
        )));
    }
    check(expr)
}

/// Check every `${{ … }}` expression embedded in `template` (and that each is
/// terminated), without evaluating them.
pub fn check_interpolation(template: &str) -> Result<(), PipelineError> {
    for expr in interpolations(template)? {
        check(expr)?;
    }
    Ok(())
}

/// Evaluate `expr` against a JSON object `ctx` (each top-level key becomes a CEL
/// variable), returning the result as JSON.
pub fn eval(expr: &str, ctx: &serde_json::Value) -> Result<serde_json::Value, PipelineError> {
    with_program(expr, |program| {
        to_json(&execute_in(program, ctx, expr)?, expr)
    })
}

/// Evaluate `expr` as a boolean guard (for `when:` and matrix predicates).
/// Anything that does not resolve to a bool is an error.
pub fn eval_bool(expr: &str, ctx: &serde_json::Value) -> Result<bool, PipelineError> {
    with_program(expr, |program| {
        let value = execute_in(program, ctx, expr)?;
        as_bool(value, expr)
    })
}

/// Run `program` once against `ctx`, under [`MAX_EVALUATION_TIME`].
fn execute_in(
    program: &Program,
    ctx: &serde_json::Value,
    expr: &str,
) -> Result<cel::Value, PipelineError> {
    let deadline = Deadline::after(MAX_EVALUATION_TIME);
    let mut context = Context::with_env(env());
    context.set_interrupt(&deadline);
    bind(&mut context, ctx, expr)?;
    execute(program, &context, expr)
}

/// Run `program` in `context`, which carries the evaluation's deadline.
fn execute(
    program: &Program,
    context: &Context<'_, '_>,
    expr: &str,
) -> Result<cel::Value, PipelineError> {
    program.execute(context).map_err(|e| {
        let why = match e {
            ExecutionError::IterationBudgetExceeded { .. } => format!(
                "evaluation stopped at the limit of {MAX_ITERATIONS} loop iterations \
                 (`all`, `exists`, `map`, `filter`)"
            ),
            ExecutionError::Interrupted => format!(
                "evaluation stopped at the time limit of {} ms",
                MAX_EVALUATION_TIME.as_millis()
            ),
            e => e.to_string(),
        };
        PipelineError::Cel(format!("`{}`: {why}", shown(expr)))
    })
}

/// A guard's value as a bool, or an error naming what it was instead.
fn as_bool(value: cel::Value, expr: &str) -> Result<bool, PipelineError> {
    match value {
        cel::Value::Bool(b) => Ok(b),
        other => Err(PipelineError::Cel(format!(
            "`{}`: expected a boolean, got `{}`",
            shown(expr),
            to_json(&other, expr)
                .map(|v| shown(&v.to_string()))
                .unwrap_or_else(|_| other.type_of().to_string())
        ))),
    }
}

/// A result as JSON, once it is known to be within [`MAX_RESULT_VALUES`] and
/// [`MAX_RESULT_BYTES`]. Items are counted as they are queued, so a list of
/// shared lists stops the count at the limit, not after walking all of it.
fn to_json(value: &cel::Value, expr: &str) -> Result<serde_json::Value, PipelineError> {
    let (mut values, mut bytes) = (1usize, 0usize);
    let mut queue = vec![value];
    while let Some(v) = queue.pop() {
        match v {
            cel::Value::List(items) => {
                values += items.len();
                if values <= MAX_RESULT_VALUES {
                    queue.extend(items.iter());
                }
            }
            cel::Value::Map(map) => {
                values += map.map.len();
                if values <= MAX_RESULT_VALUES {
                    for (k, v) in map.map.iter() {
                        if let cel::objects::Key::String(k) = k {
                            bytes += k.len();
                        }
                        queue.push(v);
                    }
                }
            }
            cel::Value::String(s) => bytes += s.len(),
            cel::Value::Bytes(b) => bytes += b.len(),
            _ => {}
        }
        if values > MAX_RESULT_VALUES {
            return Err(PipelineError::Cel(format!(
                "`{}`: the result holds more than {MAX_RESULT_VALUES} values; \
                 the limit is {MAX_RESULT_VALUES}",
                shown(expr)
            )));
        }
        if bytes > MAX_RESULT_BYTES {
            return Err(PipelineError::Cel(format!(
                "`{}`: the result holds more than {MAX_RESULT_BYTES} bytes of text; \
                 the limit is {MAX_RESULT_BYTES}",
                shown(expr)
            )));
        }
    }
    value
        .json()
        .map_err(|e| PipelineError::Cel(format!("`{}`: {e:?}", shown(expr))))
}

/// Whether `expr` calls the function or method `name` anywhere, by the
/// parser. An expression that does not parse calls nothing.
pub(crate) fn calls(expr: &str, name: &str) -> bool {
    fn walk(e: &IdedExpr, name: &str) -> bool {
        match &e.expr {
            Expr::Call(c) => {
                c.func_name == name
                    || c.target.as_deref().is_some_and(|t| walk(t, name))
                    || c.args.iter().any(|a| walk(a, name))
            }
            Expr::Select(s) => walk(&s.operand, name),
            Expr::Comprehension(c) => [
                &c.iter_range,
                &c.accu_init,
                &c.loop_cond,
                &c.loop_step,
                &c.result,
            ]
            .into_iter()
            .any(|part| walk(part, name)),
            Expr::List(l) => l.elements.iter().any(|x| walk(x, name)),
            Expr::Map(m) => m.entries.iter().any(|x| entry(&x.expr, name)),
            Expr::Struct(s) => s.entries.iter().any(|x| entry(&x.expr, name)),
            Expr::Ident(_) | Expr::Literal(_) | Expr::Unspecified => false,
        }
    }
    fn entry(e: &EntryExpr, name: &str) -> bool {
        match e {
            EntryExpr::StructField(f) => walk(&f.value, name),
            EntryExpr::MapEntry(m) => walk(&m.key, name) || walk(&m.value, name),
        }
    }
    with_program(expr, |program| Ok(walk(program.expression(), name))).unwrap_or(false)
}

/// One dimension of a product of string values, for [`eval_bool_product`].
pub(crate) struct Dim<'a> {
    pub name: &'a str,
    pub values: &'a [Arc<String>],
}

/// Evaluate the guard `expr`, parsing it once, at each of `points` of the
/// product of `dims`: point `p` binds each dimension to one of its values,
/// numbered with the last dimension changing fastest. `fixed` names are
/// bound once, to the same value at every point. The result of
/// [`eval_bool`] at each point, in order, or the first error.
pub(crate) fn eval_bool_product(
    expr: &str,
    fixed: &[(&str, Arc<String>)],
    dims: &[Dim<'_>],
    points: &[usize],
) -> Result<Vec<bool>, PipelineError> {
    with_program(expr, |program| {
        // One context, over the functions every expression has (built once,
        // `join` included). Each binding replaces the last. One deadline for
        // every point: a costly guard over a large product stops at the time
        // limit, not at the limit times the number of points.
        let deadline = Deadline::after(MAX_EVALUATION_TIME);
        let mut context = Context::with_env(env());
        context.set_interrupt(&deadline);
        for (name, value) in fixed {
            context.add_variable_from_value(*name, cel::Value::String(value.clone()));
        }
        points
            .iter()
            .map(|&point| {
                let mut rest = point;
                for d in dims.iter().rev() {
                    let n = d.values.len().max(1);
                    let value = d.values[rest % n].clone();
                    context.add_variable_from_value(d.name, cel::Value::String(value));
                    rest /= n;
                }
                as_bool(execute(program, &context, expr)?, expr)
            })
            .collect()
    })
}

/// Resolve every `${{ <cel> }}` interpolation in `template` against `ctx`.
/// String results are inserted raw (no quotes); other JSON values use their
/// compact JSON form.
pub fn interpolate(template: &str, ctx: &serde_json::Value) -> Result<String, PipelineError> {
    let (found, unterminated) = scan_interpolations(template);
    let mut out = String::new();
    let mut at = 0;
    for i in found {
        out.push_str(&template[at..i.outer.start]);
        out.push_str(&render(&eval(template[i.inner].trim(), ctx)?));
        at = i.outer.end;
    }
    if unterminated.is_some() {
        return Err(unterminated_error(template));
    }
    out.push_str(&template[at..]);
    Ok(out)
}

/// Extract the (trimmed) expressions inside each `${{ … }}` in `template`,
/// erroring if any is unterminated.
pub(crate) fn interpolations(template: &str) -> Result<Vec<&str>, PipelineError> {
    match scan_interpolations(template) {
        (_, Some(_)) => Err(unterminated_error(template)),
        (found, None) => Ok(found
            .into_iter()
            .map(|i| template[i.inner].trim())
            .collect()),
    }
}

fn unterminated_error(template: &str) -> PipelineError {
    PipelineError::Cel(format!("unterminated `${{{{` in `{template}`"))
}

/// One `${{ … }}` in a template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Interpolation {
    /// Byte range of the whole `${{ … }}`.
    pub outer: Range<usize>,
    /// Byte range of the text between `${{` and `}}`, not trimmed.
    pub inner: Range<usize>,
}

/// Each `${{ … }}` in `template`, in order, found the way [`interpolate`]
/// finds them when a Step launches: a `${{`, then the first `}}` after it.
/// The second value is the byte offset of a `${{` with no `}}` after it.
pub(crate) fn scan_interpolations(template: &str) -> (Vec<Interpolation>, Option<usize>) {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(rel) = template[at..].find("${{") {
        let start = at + rel;
        let Some(len) = template[start + 3..].find("}}") else {
            return (found, Some(start));
        };
        let inner = start + 3..start + 3 + len;
        at = inner.end + 2;
        found.push(Interpolation {
            outer: start..at,
            inner,
        });
    }
    (found, None)
}

/// One read of a variable in a parsed CEL expression: the variable, then the
/// members selected from it while each is a constant (`v.a.b`, `v["a"].b`,
/// `has(v.a)`). Found from the parser's tree, never from the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Read {
    /// The variable, without the leading `.` of a root-qualified read.
    pub var: String,
    /// The first member, when it is a constant. `None` when the variable is
    /// used whole (`size(v)`, `v` passed on) or with a computed key (`v[k]`).
    pub first: Option<String>,
    /// The member selected from `first`, when that is a constant too.
    pub second: Option<String>,
    /// The member selected from `second`, when that is a constant too.
    pub third: Option<String>,
}

/// Every read of a variable in `expr`, by the CEL parser (ADR-0076). A
/// comprehension's own variables are reported like any other name, which
/// only ever makes a caller treat the expression as reading more.
pub(crate) fn reads(expr: &str) -> Result<Vec<Read>, PipelineError> {
    with_program(expr, |program| {
        let mut out = Vec::new();
        read_walk(program.expression(), &mut out);
        Ok(out)
    })
}

/// The variable and constant members of `expr` when it is nothing else
/// (`inputs.region`, `inputs["region"]`): `["inputs", "region"]`. `None`
/// for any other expression, or one that does not parse.
pub(crate) fn path(expr: &str) -> Option<Vec<String>> {
    with_program(expr, |program| {
        let mut keys = Vec::new();
        let mut cur = program.expression();
        while let Some((operand, key, _)) = member_of(cur) {
            keys.push(key);
            cur = operand;
        }
        let Expr::Ident(name) = &cur.expr else {
            return Ok(None);
        };
        let mut out = vec![name.trim_start_matches('.').to_string()];
        for key in keys.into_iter().rev() {
            let Some(key) = key else { return Ok(None) };
            out.push(key);
        }
        Ok(Some(out))
    })
    .ok()
    .flatten()
}

/// One member step of a selection chain: the operand, the member when it is
/// a constant, and the key expression when it is computed.
fn member_of(e: &IdedExpr) -> Option<(&IdedExpr, Option<String>, Option<&IdedExpr>)> {
    match &e.expr {
        Expr::Select(s) => Some((&s.operand, Some(s.field.clone()), None)),
        Expr::Call(c)
            if c.func_name == operators::INDEX && c.target.is_none() && c.args.len() == 2 =>
        {
            match &c.args[1].expr {
                Expr::Literal(LiteralValue::String(s)) => {
                    Some((&c.args[0], Some(s.inner().to_string()), None))
                }
                _ => Some((&c.args[0], None, Some(&c.args[1]))),
            }
        }
        _ => None,
    }
}

fn read_walk(e: &IdedExpr, out: &mut Vec<Read>) {
    // The longest selection chain starting here, innermost operand last.
    let mut keys: Vec<Option<String>> = Vec::new();
    let mut computed: Vec<&IdedExpr> = Vec::new();
    let mut cur = e;
    while let Some((operand, key, key_expr)) = member_of(cur) {
        keys.push(key);
        computed.extend(key_expr);
        cur = operand;
    }
    if !keys.is_empty() {
        keys.reverse();
        match &cur.expr {
            Expr::Ident(name) => {
                let first = keys[0].clone();
                let second = first.as_ref().and(keys.get(1).cloned().flatten());
                let third = second.as_ref().and(keys.get(2).cloned().flatten());
                out.push(Read {
                    var: name.trim_start_matches('.').to_string(),
                    first,
                    second,
                    third,
                });
            }
            _ => read_walk(cur, out),
        }
        for k in computed {
            read_walk(k, out);
        }
        return;
    }
    match &e.expr {
        Expr::Ident(name) => out.push(Read {
            var: name.trim_start_matches('.').to_string(),
            first: None,
            second: None,
            third: None,
        }),
        // A selection is always a chain, handled above.
        Expr::Select(_) => {}
        Expr::Call(c) => {
            if let Some(t) = &c.target {
                read_walk(t, out);
            }
            c.args.iter().for_each(|a| read_walk(a, out));
        }
        Expr::Comprehension(c) => {
            for part in [
                &c.iter_range,
                &c.accu_init,
                &c.loop_cond,
                &c.loop_step,
                &c.result,
            ] {
                read_walk(part, out);
            }
        }
        Expr::List(l) => l.elements.iter().for_each(|x| read_walk(x, out)),
        Expr::Map(m) => m.entries.iter().for_each(|x| entry_reads(&x.expr, out)),
        Expr::Struct(s) => s.entries.iter().for_each(|x| entry_reads(&x.expr, out)),
        Expr::Literal(_) | Expr::Unspecified => {}
    }
}

fn entry_reads(e: &EntryExpr, out: &mut Vec<Read>) {
    match e {
        EntryExpr::StructField(f) => read_walk(&f.value, out),
        EntryExpr::MapEntry(m) => {
            read_walk(&m.key, out);
            read_walk(&m.value, out);
        }
    }
}

/// A list of a matrix Step's legs a condition reads (ADR-0095 §1):
/// `outputs.<name>`, each entry `{matrix, results, status}`, or
/// `run.steps.<name>`, each entry `{matrix, status}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListName {
    /// The matrix Step's id, as the condition names it.
    pub name: String,
    /// `run.steps.<name>`, not `outputs.<name>`.
    pub run: bool,
}

impl ListName {
    /// The list as written: `outputs.<name>` or `run.steps.<name>`.
    pub(crate) fn path(&self) -> String {
        match self.run {
            true => format!("run.steps.{}", self.name),
            false => format!("outputs.{}", self.name),
        }
    }
}

/// A read of a Result or a coordinate through a comprehension variable,
/// `i.results.<name>` or `i.matrix.<name>`, where a macro (`all`, `exists`,
/// `exists_one`, `map`, `filter`) binds `i` to each entry of the list
/// `outputs.<list>` or `run.steps.<list>` (ADR-0095 §1, §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoopRead {
    /// The list the variable ranges over.
    pub list: ListName,
    /// The variable, as written.
    pub var: String,
    /// `results` or `matrix`.
    pub part: &'static str,
    /// The Result or the dimension it reads.
    pub name: String,
    /// What a coordinate is compared with (`==`, `!=`, `in [...]`) when
    /// that is a literal of another type than text: `a number`, `a bool`.
    /// A coordinate is always text, so the comparison is always false.
    pub not_text: Option<&'static str>,
}

/// Every [`LoopRead`] of `expr`, by the CEL parser. A variable bound again
/// by an inner macro is that macro's own. A macro over `outputs.<list>`,
/// `run.steps.<list>` or a `filter` of either binds its variable; a macro
/// over anything else does not.
pub(crate) fn loop_reads(expr: &str) -> Result<Vec<LoopRead>, PipelineError> {
    with_program(expr, |program| {
        let mut out = Vec::new();
        loop_walk(program.expression(), &BTreeMap::new(), &mut out);
        Ok(out)
    })
}

/// The `<list>` of `e` when `e` is `outputs.<list>` and nothing else.
fn outputs_list(e: &IdedExpr) -> Option<String> {
    let (operand, key, _) = member_of(e)?;
    match &operand.expr {
        Expr::Ident(name) if name.trim_start_matches('.') == "outputs" => key,
        _ => None,
    }
}

/// The `<list>` of `e` when `e` is `run.steps.<list>` and nothing else.
fn run_steps_list(e: &IdedExpr) -> Option<String> {
    let (operand, key, _) = member_of(e)?;
    let (root, steps, _) = member_of(operand)?;
    match (&root.expr, steps.as_deref()) {
        (Expr::Ident(name), Some("steps")) if name.trim_start_matches('.') == "run" => key,
        _ => None,
    }
}

/// The list `e` names when it is `outputs.<list>` or `run.steps.<list>`
/// and nothing else.
fn named_list(e: &IdedExpr) -> Option<ListName> {
    match outputs_list(e) {
        Some(name) => Some(ListName { name, run: false }),
        None => run_steps_list(e).map(|name| ListName { name, run: true }),
    }
}

/// The list of `e` when `e` is [`named_list`] or a `filter` of one, whose
/// entries are entries of that list.
fn list_range(e: &IdedExpr) -> Option<ListName> {
    named_list(e).or_else(|| match &e.expr {
        Expr::Comprehension(c) => filter_condition(c).and(list_range(&c.iter_range)),
        _ => None,
    })
}

/// The condition of `c` when it is a `filter` (or a `map` whose transform
/// is the entry itself): its step is `cond ? @result + [v] : @result`, so
/// its result holds entries of its range.
fn filter_condition(c: &cel::common::ast::ComprehensionExpr) -> Option<&IdedExpr> {
    let Expr::Call(step) = &c.loop_step.expr else {
        return None;
    };
    let [cond, add, _] = step.args.as_slice() else {
        return None;
    };
    let Expr::Call(add) = &add.expr else {
        return None;
    };
    let is_accu = |e: &IdedExpr| matches!(&e.expr, Expr::Ident(n) if *n == c.accu_var);
    let appends_entry = match add.args.as_slice() {
        [accu, item] if is_accu(accu) => matches!(&item.expr,
            Expr::List(l) if matches!(l.elements.as_slice(),
                [only] if matches!(&only.expr, Expr::Ident(n) if *n == c.iter_var))),
        _ => false,
    };
    (step.func_name == operators::CONDITIONAL
        && add.func_name == operators::ADD
        && appends_entry
        && c.iter_var2.is_none())
    .then_some(cond)
}

/// What an `approve_when` reads of each list of a matrix Step's legs
/// (ADR-0095 §1, §3): `outputs.<name>`, `name` among `lists`, and
/// `run.steps.<name>`, `name` among `run_lists`. Returns the Result names
/// read through the entries of each `outputs` list, by list. A list is read
/// only as `size(<list>)`, or as the range of `all`, `exists`,
/// `exists_one`, `filter` or `map` (a `filter` of it counts as the list),
/// with each entry read only as `<e>.status`, `<e>.matrix.<dimension>` or,
/// in an `outputs` list, `<e>.results.<result>`. `Err` names the first
/// other use: an index, a field of the list, the list or an entry passed
/// whole, `<e>.results` whole (`'x' in e.results`). The rule follows what
/// the condition reads, so no form can test whether a Result is missing,
/// and no index names a leg by a place that moves when a leg is added.
pub(crate) fn list_uses(
    expr: &str,
    lists: &std::collections::BTreeSet<&str>,
    run_lists: &std::collections::BTreeSet<&str>,
) -> Result<BTreeMap<String, std::collections::BTreeSet<String>>, String> {
    if lists.is_empty() && run_lists.is_empty() {
        return Ok(BTreeMap::new());
    }
    let walked = with_program(expr, |program| {
        let mut w = ListWalk {
            lists,
            run_lists,
            uses: BTreeMap::new(),
            problem: None,
        };
        w.walk(program.expression(), &BTreeMap::new());
        Ok(match w.problem {
            Some(p) => Err(p),
            None => Ok(w.uses),
        })
    });
    walked.map_err(|e| e.to_string())?
}

/// The walk of [`list_uses`].
struct ListWalk<'l> {
    lists: &'l std::collections::BTreeSet<&'l str>,
    run_lists: &'l std::collections::BTreeSet<&'l str>,
    uses: BTreeMap<String, std::collections::BTreeSet<String>>,
    problem: Option<String>,
}

/// How [`list_uses`] says what an entry of a list may be read as.
fn entry_forms(list: &ListName) -> &'static str {
    match list.run {
        true => "an entry is read as `<e>.status` or `<e>.matrix.<dimension>`",
        false => {
            "an entry is read as `<e>.status`, `<e>.matrix.<dimension>` or \
             `<e>.results.<result>`"
        }
    }
}

impl ListWalk<'_> {
    fn refuse(&mut self, why: String) {
        self.problem.get_or_insert(why);
    }

    /// Whether `list` is one of the lists the condition reads.
    fn knows(&self, list: &ListName) -> bool {
        match list.run {
            true => self.run_lists.contains(list.name.as_str()),
            false => self.lists.contains(list.name.as_str()),
        }
    }

    /// The list `e` is, when it is `outputs.<list>` or `run.steps.<list>`
    /// of a list, or a `filter` of one; the filter's condition is walked
    /// with its entry.
    fn list_of(&mut self, e: &IdedExpr, bound: &BTreeMap<String, ListName>) -> Option<ListName> {
        if let Some(list) = named_list(e) {
            if !self.knows(&list) {
                return None;
            }
            if !list.run {
                self.uses.entry(list.name.clone()).or_default();
            }
            return Some(list);
        }
        let Expr::Comprehension(c) = &e.expr else {
            return None;
        };
        let cond = filter_condition(c)?;
        let list = self.list_of(&c.iter_range, bound)?;
        let mut inner = bound.clone();
        inner.remove(&c.accu_var);
        inner.insert(c.iter_var.clone(), list.clone());
        self.walk(cond, &inner);
        Some(list)
    }

    /// The list a `map` or `filter` `e` returns values from: one over a list
    /// of legs (a `filter` of the list itself is [`list_of`](Self::list_of)),
    /// or over what another such macro returns. Its parts are walked, its
    /// variable bound to an entry when it ranges over the legs.
    fn derived(&mut self, e: &IdedExpr, bound: &BTreeMap<String, ListName>) -> Option<ListName> {
        let Expr::Comprehension(c) = &e.expr else {
            return None;
        };
        // `map` and `filter` start from `[]`; `all`, `exists` and
        // `exists_one` from a boolean or a count.
        if c.iter_var2.is_some() || !matches!(c.accu_init.expr, Expr::List(_)) {
            return None;
        }
        let mut inner = bound.clone();
        inner.remove(&c.accu_var);
        inner.remove(&c.iter_var);
        let list = match self.list_of(&c.iter_range, bound) {
            Some(list) => {
                inner.insert(c.iter_var.clone(), list.clone());
                list
            }
            None => self.derived(&c.iter_range, bound)?,
        };
        for part in [&c.loop_cond, &c.loop_step, &c.result] {
            self.walk(part, &inner);
        }
        Some(list)
    }

    fn walk(&mut self, e: &IdedExpr, bound: &BTreeMap<String, ListName>) {
        if self.problem.is_some() {
            return;
        }
        if let Some(list) = self.list_of(e, bound) {
            let path = list.path();
            self.refuse(format!(
                "uses the list `{path}` whole; read it only as `size({path})` or as the list of \
                 `all`, `exists`, `exists_one`, `filter` or `map`, where {}",
                entry_forms(&list)
            ));
            return;
        }
        // What `map` or `filter` returns is read in the same forms as the
        // list: an index, `join`, `+` or `==` on it names legs by their place.
        if let Some(list) = self.derived(e, bound) {
            let path = list.path();
            self.refuse(format!(
                "uses what `map` or `filter` over the list `{path}` returns in another form; read \
                 it only as `size(...)` or as the list of `all`, `exists`, `exists_one`, `filter` \
                 or `map`, such as `{path}.all(i, i.status == 'succeeded')`"
            ));
            return;
        }
        if member_of(e).is_some() {
            self.walk_member(e, bound);
            return;
        }
        match &e.expr {
            Expr::Ident(name) if bound.contains_key(name) => {
                let list = &bound[name];
                self.refuse(format!(
                    "uses the entry `{name}` of `{}` whole; {}",
                    list.path(),
                    entry_forms(list)
                ))
            }
            Expr::Ident(name)
                if name.trim_start_matches('.') == "outputs" && !self.lists.is_empty() =>
            {
                self.refuse(
                    "reads `outputs` whole; name the Step you read, `outputs.<id>`".to_string(),
                )
            }
            Expr::Call(c) => {
                let size_of = match (c.func_name.as_str(), &c.target, c.args.as_slice()) {
                    ("size", Some(t), []) => Some(t.as_ref()),
                    ("size", None, [only]) => Some(only),
                    _ => None,
                };
                if let Some(arg) = size_of {
                    if self.list_of(arg, bound).is_some() || self.derived(arg, bound).is_some() {
                        return;
                    }
                }
                if let Some(t) = &c.target {
                    self.walk(t, bound);
                }
                c.args.iter().for_each(|a| self.walk(a, bound));
            }
            Expr::Comprehension(c) => {
                let mut inner = bound.clone();
                inner.remove(&c.accu_var);
                inner.remove(&c.iter_var);
                if let Some(v) = &c.iter_var2 {
                    inner.remove(v);
                }
                if c.iter_var2.is_some() {
                    self.walk(&c.iter_range, bound);
                } else if let Some(list) = self.list_of(&c.iter_range, bound) {
                    inner.insert(c.iter_var.clone(), list);
                } else if self.derived(&c.iter_range, bound).is_none() {
                    self.walk(&c.iter_range, bound);
                }
                self.walk(&c.accu_init, bound);
                for part in [&c.loop_cond, &c.loop_step, &c.result] {
                    self.walk(part, &inner);
                }
            }
            Expr::List(l) => l.elements.iter().for_each(|x| self.walk(x, bound)),
            Expr::Map(m) => m
                .entries
                .iter()
                .for_each(|x| self.walk_entry(&x.expr, bound)),
            Expr::Struct(st) => st
                .entries
                .iter()
                .for_each(|x| self.walk_entry(&x.expr, bound)),
            Expr::Ident(_) | Expr::Select(_) | Expr::Literal(_) | Expr::Unspecified => {}
        }
    }

    /// A selection chain: an entry's read, a read through `outputs` or
    /// `run.steps`, or a chain over any other expression.
    fn walk_member(&mut self, e: &IdedExpr, bound: &BTreeMap<String, ListName>) {
        let mut keys: Vec<Option<String>> = Vec::new();
        let mut computed: Vec<&IdedExpr> = Vec::new();
        let mut cur = e;
        while let Some((operand, key, key_expr)) = member_of(cur) {
            keys.push(key);
            computed.extend(key_expr);
            cur = operand;
        }
        keys.reverse();
        let keys: Vec<Option<&str>> = keys.iter().map(Option::as_deref).collect();
        match &cur.expr {
            Expr::Ident(name) if bound.contains_key(name) => {
                let list = bound[name].clone();
                match keys.as_slice() {
                    [Some("results"), Some(result), ..] if !list.run => {
                        self.uses
                            .entry(list.name)
                            .or_default()
                            .insert(result.to_string());
                    }
                    [Some("status")] | [Some("matrix"), Some(_)] => {}
                    _ => self.refuse(format!(
                        "reads the entry `{name}` of `{}` in another form; {}",
                        list.path(),
                        entry_forms(&list)
                    )),
                }
            }
            Expr::Ident(name) if name.trim_start_matches('.') == "outputs" => match keys.first() {
                Some(Some(list)) if self.lists.contains(list) => self.refuse(format!(
                    "indexes or reads a field of the list `outputs.{list}`; read it only as \
                     `size(outputs.{list})` or as the list of `all`, `exists`, `exists_one`, \
                     `filter` or `map`, where {}",
                    entry_forms(&ListName {
                        name: list.to_string(),
                        run: false,
                    })
                )),
                Some(None) if !self.lists.is_empty() => self.refuse(
                    "reads `outputs` with a computed name; name the Step you read, \
                     `outputs.<id>`"
                        .to_string(),
                ),
                _ => {}
            },
            // An index names a leg by its place in expansion order, which
            // moves when a leg is added.
            Expr::Ident(name) if name.trim_start_matches('.') == "run" => match keys.as_slice() {
                [Some("steps"), Some(list), ..] if self.run_lists.contains(list) => {
                    self.refuse(format!(
                        "indexes or reads a field of the list `run.steps.{list}`, one entry per \
                         leg in expansion order; read it as \
                         `run.steps.{list}.all(i, i.status == 'succeeded')`, or pick legs by \
                         their coordinate, \
                         `run.steps.{list}.filter(i, i.matrix.<dimension> == '<value>')`"
                    ))
                }
                [Some("steps"), None, ..] if !self.run_lists.is_empty() => self.refuse(
                    "reads `run.steps` with a computed name; name the Step you read, \
                     `run.steps.<id>`"
                        .to_string(),
                ),
                _ => {}
            },
            _ => self.walk(cur, bound),
        }
        for k in computed {
            self.walk(k, bound);
        }
    }

    fn walk_entry(&mut self, e: &EntryExpr, bound: &BTreeMap<String, ListName>) {
        match e {
            EntryExpr::StructField(f) => self.walk(&f.value, bound),
            EntryExpr::MapEntry(m) => {
                self.walk(&m.key, bound);
                self.walk(&m.value, bound);
            }
        }
    }
}

/// [`loop_reads`] of `e`, with `bound` the comprehension variables in
/// scope there and the list each ranges over.
fn loop_walk(e: &IdedExpr, bound: &BTreeMap<String, ListName>, out: &mut Vec<LoopRead>) {
    if member_of(e).is_some() {
        let mut keys: Vec<Option<String>> = Vec::new();
        let mut computed: Vec<&IdedExpr> = Vec::new();
        let mut cur = e;
        while let Some((operand, key, key_expr)) = member_of(cur) {
            keys.push(key);
            computed.extend(key_expr);
            cur = operand;
        }
        keys.reverse();
        match &cur.expr {
            Expr::Ident(name) => {
                let list = bound.get(name);
                if let (Some(list), [Some(part), Some(read), ..]) = (list, keys.as_slice()) {
                    let part = match part.as_str() {
                        "results" => Some("results"),
                        "matrix" => Some("matrix"),
                        _ => None,
                    };
                    if let Some(part) = part {
                        out.push(LoopRead {
                            list: list.clone(),
                            var: name.clone(),
                            part,
                            name: read.clone(),
                            not_text: None,
                        });
                    }
                }
            }
            _ => loop_walk(cur, bound, out),
        }
        for k in computed {
            loop_walk(k, bound, out);
        }
        return;
    }
    match &e.expr {
        Expr::Comprehension(c) => {
            loop_walk(&c.iter_range, bound, out);
            loop_walk(&c.accu_init, bound, out);
            let mut inner = bound.clone();
            inner.remove(&c.iter_var);
            inner.remove(&c.accu_var);
            // Over a list, a two-variable macro binds the index first.
            let value_var = match &c.iter_var2 {
                Some(v) => {
                    inner.remove(v);
                    v
                }
                None => &c.iter_var,
            };
            if let Some(list) = list_range(&c.iter_range) {
                inner.insert(value_var.clone(), list);
            }
            for part in [&c.loop_cond, &c.loop_step, &c.result] {
                loop_walk(part, &inner, out);
            }
        }
        Expr::Call(c) => {
            out.extend(compared_coordinate(c, bound));
            if let Some(t) = &c.target {
                loop_walk(t, bound, out);
            }
            c.args.iter().for_each(|a| loop_walk(a, bound, out));
        }
        Expr::List(l) => l.elements.iter().for_each(|x| loop_walk(x, bound, out)),
        Expr::Map(m) => m
            .entries
            .iter()
            .for_each(|x| loop_entry(&x.expr, bound, out)),
        Expr::Struct(s) => s
            .entries
            .iter()
            .for_each(|x| loop_entry(&x.expr, bound, out)),
        Expr::Ident(_) | Expr::Select(_) | Expr::Literal(_) | Expr::Unspecified => {}
    }
}

/// The coordinate read `c` compares with a literal that is not text, with
/// what that literal is: `<e>.matrix.<dimension>` of a variable `bound` to a
/// list, `==` or `!=` a number, bool, null or bytes literal (on either
/// side), or `in` a list holding one.
fn compared_coordinate(
    c: &cel::common::ast::CallExpr,
    bound: &BTreeMap<String, ListName>,
) -> Option<LoopRead> {
    let kind = |e: &IdedExpr| match &e.expr {
        Expr::Literal(LiteralValue::String(_)) => None,
        Expr::Literal(LiteralValue::Int(_) | LiteralValue::UInt(_) | LiteralValue::Double(_)) => {
            Some("a number")
        }
        Expr::Literal(LiteralValue::Boolean(_)) => Some("a bool"),
        Expr::Literal(LiteralValue::Null) => Some("null"),
        Expr::Literal(LiteralValue::Bytes(_)) => Some("bytes"),
        _ => None,
    };
    if c.target.is_some() {
        return None;
    }
    let (read, not_text) = match (c.func_name.as_str(), c.args.as_slice()) {
        (operators::EQUALS | operators::NOT_EQUALS, [a, b]) => {
            match (coordinate_read(a, bound), coordinate_read(b, bound)) {
                (Some(read), None) => (read, kind(b)?),
                (None, Some(read)) => (read, kind(a)?),
                _ => return None,
            }
        }
        (operators::IN, [a, b]) => {
            let read = coordinate_read(a, bound)?;
            let Expr::List(l) = &b.expr else {
                return None;
            };
            (read, l.elements.iter().find_map(kind)?)
        }
        _ => return None,
    };
    Some(LoopRead {
        not_text: Some(not_text),
        ..read
    })
}

/// The read of `e` when it is `<e>.matrix.<dimension>` and nothing else, of
/// a variable `bound` to a list.
fn coordinate_read(e: &IdedExpr, bound: &BTreeMap<String, ListName>) -> Option<LoopRead> {
    let (operand, dimension, _) = member_of(e)?;
    let (var, part, _) = member_of(operand)?;
    let Expr::Ident(name) = &var.expr else {
        return None;
    };
    let list = bound.get(name)?;
    let dimension = dimension?;
    (part.as_deref() == Some("matrix")).then(|| LoopRead {
        list: list.clone(),
        var: name.clone(),
        part: "matrix",
        name: dimension,
        not_text: None,
    })
}

/// A matrix leg's coordinate: each dimension's value.
pub(crate) type Coordinate = BTreeMap<String, String>;

/// Each `filter` of `expr` over a list of matrix legs that keeps none of
/// them (ADR-0095 §1), by the list it ranges over. `legs` holds each list's
/// legs, by its path (`outputs.plan`, `run.steps.plan`), as the Pipeline
/// compiled them, `exclude` applied. A filter is decided here only when its
/// condition reads nothing but its entry's coordinate (`i.matrix.<name>`),
/// so its value is known now: one that reads a Result, a status, an input or
/// anything else is left to the Run, and keeps every leg here. A filter of a
/// filter starts from the legs the inner one keeps.
pub(crate) fn empty_filters(
    expr: &str,
    legs: &BTreeMap<String, Vec<Coordinate>>,
) -> Result<Vec<ListName>, PipelineError> {
    if legs.is_empty() {
        return Ok(Vec::new());
    }
    with_program(expr, |program| {
        let mut out = Vec::new();
        empty_filter_walk(program.expression(), legs, &mut out);
        Ok(out)
    })
}

/// [`empty_filters`] of `e` and every expression in it.
fn empty_filter_walk(
    e: &IdedExpr,
    legs: &BTreeMap<String, Vec<Coordinate>>,
    out: &mut Vec<ListName>,
) {
    if let Expr::Comprehension(c) = &e.expr {
        if let (Some(cond), Some((list, from))) =
            (filter_condition(c), kept_legs(&c.iter_range, legs))
        {
            if !from.is_empty()
                && decided_by_coordinate(cond, &c.iter_var)
                && !from.iter().any(|coord| keeps(cond, &c.iter_var, coord))
                && !out.contains(&list)
            {
                out.push(list);
            }
        }
    }
    match &e.expr {
        Expr::Comprehension(c) => {
            for part in [
                &c.iter_range,
                &c.accu_init,
                &c.loop_cond,
                &c.loop_step,
                &c.result,
            ] {
                empty_filter_walk(part, legs, out);
            }
        }
        Expr::Call(c) => {
            if let Some(t) = &c.target {
                empty_filter_walk(t, legs, out);
            }
            c.args.iter().for_each(|a| empty_filter_walk(a, legs, out));
        }
        Expr::Select(s) => empty_filter_walk(&s.operand, legs, out),
        Expr::List(l) => l
            .elements
            .iter()
            .for_each(|x| empty_filter_walk(x, legs, out)),
        Expr::Map(m) => m.entries.iter().for_each(|x| match &x.expr {
            EntryExpr::StructField(f) => empty_filter_walk(&f.value, legs, out),
            EntryExpr::MapEntry(m) => {
                empty_filter_walk(&m.key, legs, out);
                empty_filter_walk(&m.value, legs, out);
            }
        }),
        Expr::Struct(st) => st.entries.iter().for_each(|x| match &x.expr {
            EntryExpr::StructField(f) => empty_filter_walk(&f.value, legs, out),
            EntryExpr::MapEntry(m) => {
                empty_filter_walk(&m.key, legs, out);
                empty_filter_walk(&m.value, legs, out);
            }
        }),
        Expr::Ident(_) | Expr::Literal(_) | Expr::Unspecified => {}
    }
}

/// The list `e` ranges over and the legs it yields, when `e` is a list of
/// legs in `legs` or a `filter` of one; a filter decided by coordinates
/// alone yields the legs it keeps, any other every leg it is given.
fn kept_legs<'l>(
    e: &IdedExpr,
    legs: &'l BTreeMap<String, Vec<Coordinate>>,
) -> Option<(ListName, Vec<&'l Coordinate>)> {
    if let Some(list) = named_list(e) {
        let all = legs.get(&list.path())?;
        return Some((list, all.iter().collect()));
    }
    let Expr::Comprehension(c) = &e.expr else {
        return None;
    };
    let cond = filter_condition(c)?;
    let (list, from) = kept_legs(&c.iter_range, legs)?;
    if !decided_by_coordinate(cond, &c.iter_var) {
        return Some((list, from));
    }
    let kept = from
        .into_iter()
        .filter(|coord| keeps(cond, &c.iter_var, coord))
        .collect();
    Some((list, kept))
}

/// Whether `cond` reads nothing but `<var>.matrix.<name>`, so its value for
/// a leg is known from the leg's coordinate.
fn decided_by_coordinate(cond: &IdedExpr, var: &str) -> bool {
    let mut reads = Vec::new();
    read_walk(cond, &mut reads);
    !reads.is_empty()
        && reads
            .iter()
            .all(|r| r.var == var && r.first.as_deref() == Some("matrix") && r.second.is_some())
}

/// Whether filter condition `cond`, its entry `var` the leg at `coord`,
/// keeps the leg. A condition that is not `true` or `false` there (an
/// error) keeps it: the Run decides.
fn keeps(cond: &IdedExpr, var: &str, coord: &Coordinate) -> bool {
    let deadline = Deadline::after(MAX_EVALUATION_TIME);
    let mut context = Context::with_env(env());
    context.set_interrupt(&deadline);
    let entry = serde_json::json!({ "matrix": coord });
    context.add_variable_from_value(var.to_string(), to_cel(&entry));
    !matches!(context.resolve(cond), Ok(cel::Value::Bool(false)))
}

fn loop_entry(e: &EntryExpr, bound: &BTreeMap<String, ListName>, out: &mut Vec<LoopRead>) {
    match e {
        EntryExpr::StructField(f) => loop_walk(&f.value, bound, out),
        EntryExpr::MapEntry(m) => {
            loop_walk(&m.key, bound, out);
            loop_walk(&m.value, bound, out);
        }
    }
}

/// A value as `${{ … }}` writes it into text: a string verbatim, anything
/// else its compact JSON.
pub(crate) fn render(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A JSON value as CEL sees it. An integer is an `int` whenever it fits one,
/// so a whole-number input or result does arithmetic with a literal
/// (`inputs.count + 1`); the `cel` crate's own JSON mapping makes every
/// non-negative integer a `uint`, which CEL does not add to an `int`.
fn to_cel(v: &serde_json::Value) -> cel::Value {
    use std::sync::Arc;
    match v {
        serde_json::Value::Null => cel::Value::Null,
        serde_json::Value::Bool(b) => cel::Value::Bool(*b),
        serde_json::Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => cel::Value::Int(i),
            (None, Some(u)) => cel::Value::UInt(u),
            _ => cel::Value::Float(n.as_f64().unwrap_or(f64::NAN)),
        },
        serde_json::Value::String(s) => cel::Value::String(Arc::new(s.clone())),
        serde_json::Value::Array(items) => {
            cel::Value::List(Arc::new(items.iter().map(to_cel).collect()))
        }
        serde_json::Value::Object(fields) => cel::Value::Map(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), to_cel(v)))
                .collect::<std::collections::HashMap<String, cel::Value>>()
                .into(),
        ),
    }
}

/// Bind each key of a JSON object `ctx` as a CEL variable. A null context binds
/// nothing; any non-object context is an error.
fn bind(context: &mut Context, ctx: &serde_json::Value, expr: &str) -> Result<(), PipelineError> {
    match ctx {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                context.add_variable_from_value(k.clone(), to_cel(v));
            }
            Ok(())
        }
        serde_json::Value::Null => Ok(()),
        _ => Err(PipelineError::Cel(format!(
            "`{}`: context must be a JSON object",
            shown(expr)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_path_is_a_variable_and_constant_members_only() {
        let p = |e: &str| path(e);
        assert_eq!(
            p("inputs.region"),
            Some(vec!["inputs".into(), "region".into()])
        );
        assert_eq!(
            p("inputs['region']"),
            Some(vec!["inputs".into(), "region".into()])
        );
        assert_eq!(p(".inputs"), Some(vec!["inputs".into()]));
        for e in [
            "inputs.region + ''",
            "inputs[k]",
            "size(inputs)",
            "'x'",
            "1 +",
        ] {
            assert_eq!(p(e), None, "{e}");
        }
    }

    #[test]
    fn eval_bool_reads_context_variables() {
        let ctx = json!({ "event": { "branch": "main" } });
        assert!(eval_bool("event.branch == 'main'", &ctx).unwrap());
        assert!(!eval_bool("event.branch == 'dev'", &ctx).unwrap());
    }

    #[test]
    fn non_boolean_guard_is_an_error() {
        let ctx = json!({});
        assert!(eval_bool("1 + 1", &ctx).is_err());
    }

    #[test]
    fn interpolation_resolves_strings_and_numbers() {
        let ctx = json!({ "matrix": { "os": "linux" }, "n": 3 });
        assert_eq!(
            interpolate("build-${{ matrix.os }}-${{ n }}", &ctx).unwrap(),
            "build-linux-3"
        );
        // No interpolation → passthrough.
        assert_eq!(interpolate("plain", &ctx).unwrap(), "plain");
    }

    #[test]
    fn malformed_expression_fails_the_check() {
        assert!(check("1 +").is_err());
        assert!(check("event.branch == 'main'").is_ok());
    }

    #[test]
    fn unterminated_interpolation_is_rejected() {
        assert!(check_interpolation("oops ${{ x ").is_err());
        assert!(check_interpolation("ok ${{ x }} done").is_ok());
    }

    // --- size and nesting limits (git-bug af7ef4d) --------------------------
    //
    // A stack overflow in the CEL parser or evaluator aborts the process, so
    // every case below runs on a 2 MiB thread — the stack of a tokio worker,
    // which is where the server calls into this module. Before the fix, each
    // of these aborted the test binary (in debug; the 1,000-paren case also in
    // release) instead of failing.

    /// Run `f` on a thread with a tokio worker's default stack.
    fn on_worker_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }

    /// `head` followed by as many `unit`s as fit in `len` bytes.
    fn chain(head: &str, unit: &str, len: usize) -> String {
        let mut s = head.to_string();
        while s.len() + unit.len() <= len {
            s.push_str(unit);
        }
        s
    }

    fn nested(open: &str, close: &str, depth: usize) -> String {
        format!("{}1{}", open.repeat(depth), close.repeat(depth))
    }

    fn limits_ctx() -> serde_json::Value {
        json!({ "t": true, "f": false, "x": 1, "l": [[1]], "a": {} })
    }

    #[test]
    fn nesting_at_the_limit_evaluates_and_one_more_is_rejected() {
        on_worker_stack(|| {
            let ctx = limits_ctx();
            let at = nested("(", ")", MAX_EXPRESSION_NESTING);
            assert_eq!(eval(&at, &ctx).unwrap(), json!(1));
            let lists = nested("[", "]", MAX_EXPRESSION_NESTING);
            assert!(eval(&lists, &ctx).is_ok());

            for over in [
                nested("(", ")", MAX_EXPRESSION_NESTING + 1),
                nested("[", "]", MAX_EXPRESSION_NESTING + 1),
                // The shape that aborted a release build of cel 0.10.
                nested("(", ")", 1000),
            ] {
                let err = check(&over).unwrap_err().to_string();
                assert!(err.contains("the limit is 64"), "{err}");
            }
            // Mixed bracket kinds count together.
            let mixed = format!("{}1{}", "([".repeat(33), "])".repeat(33));
            assert!(check(&mixed)
                .unwrap_err()
                .to_string()
                .contains("nest 66 deep"));
        });
    }

    #[test]
    fn longest_left_recursive_chains_evaluate_without_overflowing() {
        on_worker_stack(|| {
            let ctx = limits_ctx();
            let max = MAX_EXPRESSION_BYTES;
            // `&&` and `||` chains of any length the size limit allows parse
            // and evaluate.
            assert_eq!(eval(&chain("t", "&&t", max), &ctx).unwrap(), json!(true));
            assert_eq!(eval(&chain("f", "||f", max), &ctx).unwrap(), json!(false));
            // Every other chain (`1+1+…`, the deepest per byte, and member,
            // index and comparison chains) stops at `cel`'s parser recursion
            // limit of 96: the longest is a submit-time error, not an abort,
            // and 96 links evaluate.
            for (head, unit) in [
                ("1", "+1"),
                ("x", "+x"),
                ("1", "*1"),
                ("a", ".b"),
                ("l", "[0]"),
                ("1", "<1"),
            ] {
                let err = check(&chain(head, unit, max)).unwrap_err().to_string();
                assert!(err.contains("Recursion limit"), "{}", shown(&err));
                check(&format!("{head}{}", unit.repeat(96))).unwrap();
            }
            assert_eq!(
                eval(&format!("1{}", "+1".repeat(96)), &ctx).unwrap(),
                json!(97)
            );
            assert_eq!(
                eval(&format!("x{}", "*x".repeat(96)), &ctx).unwrap(),
                json!(1)
            );
            // Member, index and comparison chains fail at the first missing
            // field or type mismatch: an error, not an abort.
            for deep in [
                format!("a{}", ".b".repeat(96)),
                format!("l{}", "[0]".repeat(96)),
                format!("1{}", "<1".repeat(96)),
            ] {
                assert!(eval(&deep, &ctx).is_err());
            }
            // A ternary chain nests to the right, under the same limit.
            let ternary = format!("{}1", "t?1:".repeat((max - 1) / 4));
            let err = check(&ternary).unwrap_err().to_string();
            assert!(err.contains("Recursion limit"), "{}", shown(&err));
            let ternary = format!("{}1", "t?1:".repeat(64));
            assert_eq!(eval(&ternary, &ctx).unwrap(), json!(1));
            // A long flat list literal.
            let list = format!("size({}])", chain("[1", ",1", max - 7));
            assert!(list.len() <= max);
            assert!(eval(&list, &ctx).is_ok());
        });
    }

    #[test]
    fn expression_over_the_size_limit_is_rejected_before_parsing() {
        on_worker_stack(|| {
            check(&chain("t", "&&t", MAX_EXPRESSION_BYTES)).unwrap();
            // 10 KB: the chain the ADR-0075 spike found aborts cel 0.15 in release.
            for over in [
                chain("1", "+1", MAX_EXPRESSION_BYTES + 2),
                chain("a", ".b", 10_000),
            ] {
                let err = check(&over).unwrap_err().to_string();
                assert!(err.contains("the limit is 4096 bytes"), "{err}");
                // The error quotes the start of the expression, not all of it.
                assert!(err.len() < 200, "{err}");
            }
            let template = format!("img:${{{{ {} }}}}", chain("1", "+1", 5000));
            let err = check_interpolation(&template).unwrap_err().to_string();
            assert!(err.contains("the limit is 4096 bytes"), "{err}");
        });
    }

    // --- evaluation cost limits (git-bug b9f449f) ----------------------------

    /// A context with `l`, a list of `n` numbers: what a 64 KiB Result holds.
    fn list_ctx(n: usize) -> serde_json::Value {
        json!({ "l": vec![0; n] })
    }

    #[test]
    fn a_loop_in_a_loop_over_a_large_list_stops_with_the_reason() {
        let ctx = list_ctx(30_000);
        let started = std::time::Instant::now();
        // The expression the red team found: about 10^9 operations unbounded.
        let err = eval_bool("l.map(x, l.map(y, l)).size() > 0", &ctx)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("loop iterations") || err.contains("time limit"),
            "{err}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        // 400 × 400 = 160,000 iterations, over the limit.
        let err = eval_bool("l.all(x, !l.exists(y, false))", &list_ctx(400))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("loop iterations") || err.contains("time limit"),
            "{err}"
        );
    }

    #[test]
    fn a_costly_loop_body_stops_at_the_time_limit() {
        let ctx = list_ctx(30_000);
        let started = std::time::Instant::now();
        // 30,000 iterations, within the iteration limit, each copying 60,000 items.
        let err = eval_bool("l.map(x, l + l).size() > 0", &ctx)
            .unwrap_err()
            .to_string();
        assert!(err.contains("time limit of 250 ms"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn a_result_too_large_to_write_out_is_an_error() {
        let ctx = list_ctx(400);
        // Cheap to build (each item is the same list), 160,000 values as JSON.
        let err = eval("l.map(x, l)", &ctx).unwrap_err().to_string();
        assert!(err.contains("more than 100000 values"), "{err}");
        let err = interpolate("${{ l.map(x, l) }}", &ctx)
            .unwrap_err()
            .to_string();
        assert!(err.contains("more than 100000 values"), "{err}");
        // A guard that is not a bool says what it was, without writing it out.
        let err = eval_bool("l.map(x, l)", &ctx).unwrap_err().to_string();
        assert!(err.contains("expected a boolean, got `list`"), "{err}");
        let big = json!({ "s": "a".repeat(MAX_RESULT_BYTES) });
        let err = eval("[s, s]", &big).unwrap_err().to_string();
        assert!(err.contains("bytes of text"), "{err}");
    }

    #[test]
    fn expressions_within_the_limits_evaluate() {
        // One pass over a 30,000-item list, and a 200 × 200 nested loop.
        assert!(eval_bool("l.all(x, x == 0)", &list_ctx(30_000)).unwrap());
        assert!(eval_bool("l.all(x, l.exists(y, y == x))", &list_ctx(200)).unwrap());
        assert_eq!(
            eval("l.map(x, x + 1).size()", &list_ctx(30_000)).unwrap(),
            json!(30_000)
        );
    }

    #[test]
    fn brackets_in_strings_and_comments_do_not_count_towards_nesting() {
        let deep = "(".repeat(100);
        assert_eq!(max_nesting(&format!("'{deep}' == x")), 0);
        assert_eq!(max_nesting(&format!("\"{deep}\" == x")), 0);
        assert_eq!(max_nesting(&format!("'''a'b\n{deep}''' == x")), 0);
        assert_eq!(max_nesting(&format!("b'{deep}' == x")), 0);
        assert_eq!(max_nesting(&format!("// it's {deep}\nx")), 0);
        // An escaped quote does not end the string...
        assert_eq!(max_nesting(&format!(r"'\'{deep}' == x")), 0);
        // ...except in a raw string, where `\` is literal, so the brackets
        // after its closing quote count.
        assert_eq!(max_nesting(&format!(r"r'\' + ({deep}")), 101);
        // `bar` is an identifier, not a raw/bytes prefix.
        assert_eq!(max_nesting(&format!(r"bar'\'' + {deep}")), 100);
        // A single-quoted string cannot span lines; what follows is code.
        assert_eq!(max_nesting(&format!("'unterminated\n{deep}")), 100);
        assert_eq!(max_nesting("(a[b]{c[d]})"), 3);
        on_worker_stack(move || check(&format!("'{deep}' == 'x'")).unwrap());
    }

    #[test]
    fn the_scan_finds_interpolations_as_a_launch_does() {
        let text = "a ${{ x }}b${{y}}} ${{ z";
        let (found, open) = scan_interpolations(text);
        let shown: Vec<(&str, &str)> = found
            .iter()
            .map(|i| (&text[i.outer.clone()], &text[i.inner.clone()]))
            .collect();
        assert_eq!(shown, vec![("${{ x }}", " x "), ("${{y}}", "y")]);
        assert_eq!(open, Some(19));
        assert_eq!(scan_interpolations("none").0, vec![]);
    }

    #[test]
    fn json_values_bind_with_their_cel_types() {
        let ctx =
            json!({ "n": null, "i": 5, "u": u64::MAX, "f": 1.5, "l": [1], "m": { "k": "v" } });
        assert_eq!(
            eval(
                "[n == null, i + 1 == 6, u > 0u, f > 1.0, l[0] == 1, m.k == 'v']",
                &ctx
            )
            .unwrap(),
            json!([true, true, true, true, true, true])
        );
    }

    #[test]
    fn reads_name_each_variable_and_its_constant_members_by_the_parser() {
        let got = |expr: &str| {
            reads(expr)
                .unwrap()
                .into_iter()
                .map(|r| (r.var, r.first, r.second))
                .collect::<Vec<_>>()
        };
        let read = |v: &str, a: Option<&str>, b: Option<&str>| {
            (v.to_string(), a.map(String::from), b.map(String::from))
        };
        assert_eq!(got("1 + 2"), vec![]);
        assert_eq!(
            got(r#"has(outputs.a) ? outputs["b"].v : [outputs.c][0].d.size()"#),
            vec![
                read("outputs", Some("a"), None),
                read("outputs", Some("b"), Some("v")),
                read("outputs", Some("c"), None),
            ]
        );
        assert_eq!(
            got(r#"{"k": .inputs.a}.k + inputs .b + 'inputs.x'"#),
            vec![
                read("inputs", Some("a"), None),
                read("inputs", Some("b"), None)
            ]
        );
        // A computed key, or the variable used whole, names no member; the
        // key's own reads are found too.
        assert_eq!(
            got("outputs[matrix.k].v"),
            vec![read("outputs", None, None), read("matrix", Some("k"), None)]
        );
        assert_eq!(got("size(inputs)"), vec![read("inputs", None, None)]);
        assert_eq!(
            got("x.outputs.b"),
            vec![read("x", Some("outputs"), Some("b"))]
        );
        assert!(reads("outputs.").is_err());
    }

    #[test]
    fn eval_bool_product_checks_each_point() {
        let a: Vec<Arc<String>> = ["x", "y"].map(|v| Arc::new(v.to_string())).to_vec();
        let b: Vec<Arc<String>> = ["1", "2", "3"].map(|v| Arc::new(v.to_string())).to_vec();
        let dims = [
            Dim {
                name: "a",
                values: &a,
            },
            Dim {
                name: "b",
                values: &b,
            },
        ];
        let fixed = [("c", Arc::new("z".to_string()))];
        // Point 4 is (a = y, b = 2).
        assert_eq!(
            eval_bool_product(
                "a == 'y' && b == '2' && c == 'z'",
                &fixed,
                &dims,
                &[0, 4, 5]
            )
            .unwrap(),
            vec![false, true, false]
        );
        let err = eval_bool_product("a", &[], &dims, &[0])
            .unwrap_err()
            .to_string();
        assert!(err.contains("expected a boolean"), "{err}");
        assert!(eval_bool_product("missing", &[], &dims, &[0]).is_err());
        assert!(eval_bool_product("1 +", &[], &dims, &[]).is_err());
    }

    /// A matrix `exclude` may call `join`, as any other expression may.
    #[test]
    fn eval_bool_product_has_join() {
        let os: Vec<Arc<String>> = vec![Arc::new("linux".to_string())];
        let arch: Vec<Arc<String>> = ["amd64", "arm64"].map(|v| Arc::new(v.to_string())).to_vec();
        let dims = [
            Dim {
                name: "arch",
                values: &arch,
            },
            Dim {
                name: "os",
                values: &os,
            },
        ];
        assert_eq!(
            eval_bool_product(
                r#"[os, arch].join("/") == "linux/arm64""#,
                &[],
                &dims,
                &[0, 1]
            )
            .unwrap(),
            vec![false, true]
        );
    }

    /// `<list>.join()` and `<list>.join(<sep>)`: the list's strings in
    /// order with the separator between; a list holding anything but
    /// strings, or a separator that is not a string, is an error.
    #[test]
    fn join_table() {
        let ctx = json!({});
        for (expr, want) in [
            ("[].join()", ""),
            (r#"["a"].join(",")"#, "a"),
            (r#"["a", "b"].join("\n")"#, "a\nb"),
            (r#"["a", "b"].join()"#, "ab"),
            (r#"["a", "b", "c"].join(", ")"#, "a, b, c"),
        ] {
            assert_eq!(eval(expr, &ctx).unwrap(), json!(want), "{expr}");
        }
        for expr in ["[1].join()", r#"["a", 1].join(",")"#, r#"["a"].join(1)"#] {
            assert!(eval(expr, &ctx).is_err(), "{expr}");
        }
        assert!(eval_bool(r#"["a"].join() == "a""#, &ctx).unwrap());
        // In a template, over a list from the context.
        assert_eq!(
            interpolate(
                "${{ xs.map(x, x.n).join(\"-\") }}",
                &json!({ "xs": [{ "n": "1" }, { "n": "2" }] })
            )
            .unwrap(),
            "1-2"
        );
    }

    /// `calls` finds a call to `join` wherever the parser puts it, and
    /// nothing in a string literal, another name, or text that does not
    /// parse.
    #[test]
    fn calls_finds_join() {
        for expr in [
            r#"["a"].join()"#,
            "xs.map(x, [x].join(','))",
            "{'k': xs.join()}",
            "size(xs.join()) > 0",
            "xs.join(',') == 'a' ? 1 : 2",
        ] {
            assert!(calls(expr, "join"), "{expr}");
        }
        for expr in [
            "'join'",
            "xs.joined()",
            "join",
            "echo join",
            "1 +",
            "xs.size()",
        ] {
            assert!(!calls(expr, "join"), "{expr}");
        }
    }
}
