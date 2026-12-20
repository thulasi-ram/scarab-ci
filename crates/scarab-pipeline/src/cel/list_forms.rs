//! The forms a condition reads a matrix Step's legs in, as a list
//! (ADR-0095 §1): `outputs.<id>` of a matrix need, `run.steps.<id>` of a
//! matrix Step. The compile checks (`validate/checks.rs`,
//! `validate/condition_reads.rs`) call it, and `render/condition.rs` when a
//! Run decides a condition. It reads only the CEL tree, so it sits in
//! `cel`, below both `validate` and `render`.
//!
//! - [`list_uses`]: the forms an `approve_when` may read a list in, so no
//!   form can ask whether a Result is missing or name a leg by its place.
//! - [`loop_reads`]: the reads through a macro's variable (`i.results.x`,
//!   `i.matrix.d`) and the literals a coordinate is compared with, checked
//!   against what the matrix Step declares.
//! - [`empty_filters`]: the `filter`s that keep no leg, decided from the
//!   compiled legs' coordinates.
//! - [`empty_filter_at_run`]: the same, decided when a Run decides the
//!   condition, where a filter may also compare a coordinate with `inputs`.
//! - [`outside_comparisons`]: a coordinate compared with a value that is not
//!   a literal outside a `filter`, which `all` over no matching leg hides.
//!
//! All of it reads the parser's tree, never the text.

use std::collections::BTreeMap;

use ::cel::common::ast::{operators, EntryExpr, Expr, IdedExpr, LiteralValue};

use crate::cel::{eval_node_bools, member_of, read_walk, with_ast};
use crate::PipelineError;

/// The most legs of matrix Steps one compile evaluates a `filter` condition
/// for, to refuse a filter over the legs that keeps none of them (ADR-0095
/// §1), on the scale of
/// [`MAX_MATRIX_EXCLUDE_CHECKS`](crate::MAX_MATRIX_EXCLUDE_CHECKS). Past it,
/// filters are left to the Run: nothing is refused.
pub(crate) const MAX_FILTER_LEG_CHECKS: usize = 1 << 18;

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
    /// The literal a coordinate is compared with (`==`, `!=`, `in [...]`),
    /// when it is one; `None` for any other read.
    pub compared: Option<Compared>,
}

/// What a coordinate is compared with, in a [`LoopRead`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Compared {
    /// Text: each value, one for `==` and `!=`, each of an `in` list.
    Text(Vec<String>),
    /// A literal of another type, `a number`, `a bool`, `a list`: a
    /// coordinate is text, so it is never equal.
    NotText(&'static str),
    /// The coordinate is the container of an `in` (`'ba' in i.matrix.d`),
    /// which text is not.
    Container,
}

/// Every [`LoopRead`] of `expr`, by the CEL parser. A variable bound again
/// by an inner macro is that macro's own. A macro over `outputs.<list>`,
/// `run.steps.<list>` or a `filter` of either binds its variable; a macro
/// over anything else does not.
pub(crate) fn loop_reads(expr: &str) -> Result<Vec<LoopRead>, PipelineError> {
    with_ast(expr, |ast| {
        let mut out = Vec::new();
        loop_walk(ast, &BTreeMap::new(), &mut out);
        out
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
fn filter_condition(c: &::cel::common::ast::ComprehensionExpr) -> Option<&IdedExpr> {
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
    let walked = with_ast(expr, |ast| {
        let mut w = ListWalk {
            lists,
            run_lists,
            uses: BTreeMap::new(),
            problem: None,
        };
        w.walk(ast, &BTreeMap::new());
        match w.problem {
            Some(p) => Err(p),
            None => Ok(w.uses),
        }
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
                let accumulator = |e: &IdedExpr| match &e.expr {
                    Expr::Ident(a) => a.starts_with('@'),
                    _ => false,
                };
                match (c.func_name.as_str(), &c.target, c.args.as_slice()) {
                    // The step `map` and `filter` add each value with,
                    // `@result + [<value>]`: the value is what is read.
                    (operators::ADD, None, [accu, item]) if accumulator(accu) => {
                        if let Expr::List(l) = &item.expr {
                            l.elements.iter().for_each(|x| self.walk(x, bound));
                            return;
                        }
                    }
                    // Membership in what `map` or `filter` returns does not
                    // depend on the order of the legs.
                    (operators::IN, None, [x, of])
                        if matches!(of.expr, Expr::Comprehension(_))
                            && (self.list_of(of, bound).is_some()
                                || self.derived(of, bound).is_some()) =>
                    {
                        self.walk(x, bound);
                        return;
                    }
                    _ => {}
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
                let over_list = if c.iter_var2.is_some() {
                    false
                } else if let Some(list) = self.list_of(&c.iter_range, bound) {
                    inner.insert(c.iter_var.clone(), list);
                    true
                } else if entry_result(&c.iter_range, bound) {
                    // A list-valued Result an entry declares: read as any
                    // other Result of it.
                    self.walk(&c.iter_range, bound);
                    true
                } else {
                    self.derived(&c.iter_range, bound).is_some()
                };
                if !over_list {
                    // Inside a condition over a list, a macro over anything
                    // else could carry an entry's values past these forms.
                    if let Some(outer) = bound.values().next() {
                        self.refuse(format!(
                            "ranges a macro over something other than a matrix list inside a \
                             condition over `{}`; read `.status`, `.matrix.<dimension>` or \
                             `.results.<result>` of the entry directly in `all`, `exists` or \
                             `filter`",
                            outer.path()
                        ));
                        return;
                    }
                    self.walk(&c.iter_range, bound);
                }
                self.walk(&c.accu_init, bound);
                for part in [&c.loop_cond, &c.loop_step, &c.result] {
                    self.walk(part, &inner);
                }
            }
            // A list or map built from an entry would carry its values past
            // these forms.
            Expr::List(_) | Expr::Map(_) | Expr::Struct(_) if reads_any(e, bound) => {
                let path = bound
                    .values()
                    .next()
                    .map(ListName::path)
                    .unwrap_or_default();
                self.refuse(format!(
                    "builds a list or map from an entry of `{path}`; read `.status`, \
                     `.matrix.<dimension>` or `.results.<result>` of the entry directly in \
                     `all`, `exists` or `filter`"
                ));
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

/// Whether `e` is `<e>.results.<name>` of a variable `bound` to an entry of
/// an `outputs` list, and nothing else.
fn entry_result(e: &IdedExpr, bound: &BTreeMap<String, ListName>) -> bool {
    let Some((operand, Some(_), _)) = member_of(e) else {
        return false;
    };
    let Some((var, part, _)) = member_of(operand) else {
        return false;
    };
    matches!((&var.expr, part.as_deref()), (Expr::Ident(v), Some("results"))
        if bound.get(v).is_some_and(|l| !l.run))
}

/// Whether `e` reads one of the variables `bound` to a list's entries.
fn reads_any(e: &IdedExpr, bound: &BTreeMap<String, ListName>) -> bool {
    if bound.is_empty() {
        return false;
    }
    let mut reads = Vec::new();
    read_walk(e, &mut reads);
    reads.iter().any(|r| bound.contains_key(&r.var))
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
                            compared: None,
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

/// The coordinate read `c` compares with a literal, with what it is
/// compared with: `<e>.matrix.<dimension>` of a variable `bound` to a list,
/// `==` or `!=` a literal (on either side), or `in` a list of literals.
fn compared_coordinate(
    c: &::cel::common::ast::CallExpr,
    bound: &BTreeMap<String, ListName>,
) -> Option<LoopRead> {
    /// Text, or what other literal it is; `None` for an expression that is
    /// not a literal.
    fn literal(e: &IdedExpr) -> Option<Result<String, &'static str>> {
        let Expr::Literal(v) = &e.expr else {
            return None;
        };
        Some(match v {
            LiteralValue::String(s) => Ok(s.inner().to_string()),
            LiteralValue::Int(_) | LiteralValue::UInt(_) | LiteralValue::Double(_) => {
                Err("a number")
            }
            LiteralValue::Boolean(_) => Err("a bool"),
            LiteralValue::Null => Err("null"),
            LiteralValue::Bytes(_) => Err("bytes"),
        })
    }
    if c.target.is_some() {
        return None;
    }
    let (read, values) = match (c.func_name.as_str(), c.args.as_slice()) {
        (operators::EQUALS | operators::NOT_EQUALS, [a, b]) => {
            // A list or a map is never equal to text either.
            let operand = |e: &IdedExpr| {
                literal(e).or(match &e.expr {
                    Expr::List(_) => Some(Err("a list")),
                    Expr::Map(_) => Some(Err("a map")),
                    _ => None,
                })
            };
            match (coordinate_read(a, bound), coordinate_read(b, bound)) {
                (Some(read), None) => (read, vec![operand(b)?]),
                (None, Some(read)) => (read, vec![operand(a)?]),
                _ => return None,
            }
        }
        (operators::IN, [_, b]) if coordinate_read(b, bound).is_some() => {
            let read = coordinate_read(b, bound)?;
            return Some(LoopRead {
                compared: Some(Compared::Container),
                ..read
            });
        }
        (operators::IN, [a, b]) => {
            let read = coordinate_read(a, bound)?;
            let Expr::List(l) = &b.expr else {
                return None;
            };
            // Each literal of the list counts, beside values only the Run
            // knows (`in ['a', inputs.x]`).
            let values: Vec<_> = l.elements.iter().map(literal).collect();
            if values.iter().any(Option::is_none) {
                let kind = values
                    .iter()
                    .flatten()
                    .find_map(|v| v.as_ref().err().copied())?;
                return Some(LoopRead {
                    compared: Some(Compared::NotText(kind)),
                    ..read
                });
            }
            (read, values.into_iter().flatten().collect())
        }
        _ => return None,
    };
    let compared = match values.iter().find_map(|v| v.as_ref().err().copied()) {
        Some(kind) => Compared::NotText(kind),
        None => Compared::Text(values.into_iter().filter_map(Result::ok).collect()),
    };
    Some(LoopRead {
        compared: Some(compared),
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
        compared: None,
    })
}

/// A matrix leg's coordinate: each dimension's value.
pub(crate) type Coordinate = BTreeMap<String, String>;

/// Each `filter` of `expr` over a list of matrix legs that keeps none of
/// them (ADR-0095 §1), by the list it ranges over. `legs` holds each list's
/// legs, by its path (`outputs.plan`, `run.steps.plan`), as the Pipeline
/// compiled them, `exclude` applied. A filter is decided here by the parts
/// of its condition that read nothing but its entry's coordinate
/// (`i.matrix.<name>`): the whole condition, or the conjuncts of a
/// top-level `&&` that do. A leg those keep may still be dropped by the
/// rest, which the Run decides, so a filter they keep no leg of keeps no
/// leg. One with no such part is left to the Run. A filter of a filter
/// starts from the legs the inner one keeps.
///
/// Each leg a condition is evaluated for spends one of `budget`, which the
/// caller shares across a compile; once it is spent, nothing more is
/// decided here.
pub(crate) fn empty_filters(
    expr: &str,
    legs: &BTreeMap<String, Vec<Coordinate>>,
    budget: &mut usize,
) -> Result<Vec<ListName>, PipelineError> {
    if legs.is_empty() {
        return Ok(Vec::new());
    }
    with_ast(expr, |ast| {
        let mut walk = FilterWalk {
            legs,
            fixed: &serde_json::Map::new(),
            budget: &mut *budget,
            memo: std::collections::HashMap::new(),
            out: Vec::new(),
        };
        walk.walk(ast);
        walk.out
    })
}

/// The path of the first list of matrix legs that a `filter` of `expr`
/// keeps no leg of when a Run decides the condition (ADR-0095 §1, §2):
/// `outputs.<name>` or `run.steps.<name>`. `ctx` is the condition's
/// context, where such a list holds its legs, each with its `matrix`.
///
/// A filter is decided as [`empty_filters`] decides it when the Pipeline
/// compiles, by the parts of its condition that read its entry's coordinate,
/// and here also any variable of `ctx`, whose values the compile does not
/// know: `i.matrix.env == inputs.env` or `i.matrix.env ==
/// outputs.choose.env`, when no leg has that `env`, keeps no leg. A part
/// that reads its entry's Results or status, or another macro's variable,
/// is left out, so a filter that keeps no leg because of what the legs did
/// (`i.results.changes > 0`) is not counted.
pub(crate) fn empty_filter_at_run(expr: &str, ctx: &serde_json::Value) -> Option<String> {
    let mut legs: BTreeMap<String, Vec<Coordinate>> = BTreeMap::new();
    let lists = [
        ("outputs", ctx.get("outputs")),
        ("run.steps", ctx.get("run").and_then(|run| run.get("steps"))),
    ];
    for (prefix, map) in lists {
        let Some(map) = map.and_then(serde_json::Value::as_object) else {
            continue;
        };
        for (name, list) in map {
            // A list of legs holds a `matrix` in each entry; a plain need's
            // Results are an object.
            let Some(entries) = list.as_array() else {
                continue;
            };
            let coordinates: Option<Vec<Coordinate>> = entries
                .iter()
                .map(|entry| {
                    let matrix = entry.get("matrix")?.as_object()?;
                    Some(
                        matrix
                            .iter()
                            .map(|(k, v)| {
                                let v = v.as_str().map_or_else(|| v.to_string(), str::to_string);
                                (k.clone(), v)
                            })
                            .collect(),
                    )
                })
                .collect();
            if let Some(coordinates) = coordinates {
                legs.insert(format!("{prefix}.{name}"), coordinates);
            }
        }
    }
    if legs.is_empty() {
        return None;
    }
    let fixed = ctx.as_object()?;
    let mut budget = MAX_FILTER_LEG_CHECKS;
    with_ast(expr, |ast| {
        let mut walk = FilterWalk {
            legs: &legs,
            fixed,
            budget: &mut budget,
            memo: std::collections::HashMap::new(),
            out: Vec::new(),
        };
        walk.walk(ast);
        walk.out.first().map(ListName::path)
    })
    .ok()
    .flatten()
}

/// The walk of [`empty_filters`] and [`empty_filter_at_run`].
struct FilterWalk<'l, 'b> {
    legs: &'l BTreeMap<String, Vec<Coordinate>>,
    /// The variables besides its entry's coordinate a part of a filter
    /// condition may read: none when the Pipeline compiles, the
    /// condition's context when a Run decides it.
    fixed: &'l serde_json::Map<String, serde_json::Value>,
    budget: &'b mut usize,
    /// What [`kept`](Self::kept) found for each expression, by its id, so a
    /// chain of filters is decided once per filter.
    memo: std::collections::HashMap<u64, Option<(ListName, Vec<usize>)>>,
    out: Vec<ListName>,
}

impl FilterWalk<'_, '_> {
    fn walk(&mut self, e: &IdedExpr) {
        if let Expr::Comprehension(c) = &e.expr {
            if filter_condition(c).is_some() {
                let from = self.kept(&c.iter_range).map(|(_, legs)| legs.len());
                if let (Some(from), Some((list, kept))) = (from, self.kept(e)) {
                    if from > 0 && kept.is_empty() && !self.out.contains(&list) {
                        self.out.push(list);
                    }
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
                    self.walk(part);
                }
            }
            Expr::Call(c) => {
                if let Some(t) = &c.target {
                    self.walk(t);
                }
                c.args.iter().for_each(|a| self.walk(a));
            }
            Expr::Select(s) => self.walk(&s.operand),
            Expr::List(l) => l.elements.iter().for_each(|x| self.walk(x)),
            Expr::Map(m) => m.entries.iter().for_each(|x| self.walk_entry(&x.expr)),
            Expr::Struct(st) => st.entries.iter().for_each(|x| self.walk_entry(&x.expr)),
            Expr::Ident(_) | Expr::Literal(_) | Expr::Unspecified => {}
        }
    }

    fn walk_entry(&mut self, e: &EntryExpr) {
        match e {
            EntryExpr::StructField(f) => self.walk(&f.value),
            EntryExpr::MapEntry(m) => {
                self.walk(&m.key);
                self.walk(&m.value);
            }
        }
    }

    /// The list `e` ranges over and the indexes of the legs it yields, when
    /// `e` is a list of legs or a `filter` of one. A filter yields the legs
    /// its coordinate parts keep, or every leg it is given when it has none
    /// or the budget is spent.
    fn kept(&mut self, e: &IdedExpr) -> Option<(ListName, Vec<usize>)> {
        if let Some(found) = self.memo.get(&e.id) {
            return found.clone();
        }
        let found = self.decide(e);
        self.memo.insert(e.id, found.clone());
        found
    }

    fn decide(&mut self, e: &IdedExpr) -> Option<(ListName, Vec<usize>)> {
        if let Some(list) = named_list(e) {
            let all = self.legs.get(&list.path())?;
            return Some((list, (0..all.len()).collect()));
        }
        let Expr::Comprehension(c) = &e.expr else {
            return None;
        };
        let cond = filter_condition(c)?;
        let (list, from) = self.kept(&c.iter_range)?;
        let parts = coordinate_parts(cond, &c.iter_var, self.fixed);
        let cost = from.len().saturating_mul(parts.len());
        if parts.is_empty() || *self.budget < cost {
            return Some((list, from));
        }
        *self.budget -= cost;
        let legs = &self.legs[&list.path()];
        // A point's variables stay bound until a later point binds them
        // again, so the fixed ones are bound once, at the first point. The
        // entry is bound after them, so it hides one of the same name, as
        // the macro does.
        let points: Vec<Vec<(String, serde_json::Value)>> = from
            .iter()
            .enumerate()
            .map(|(n, &i)| {
                let mut point: Vec<(String, serde_json::Value)> = match n {
                    0 => self
                        .fixed
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                    _ => Vec::new(),
                };
                point.push((c.iter_var.clone(), serde_json::json!({ "matrix": legs[i] })));
                point
            })
            .collect();
        // A leg a part is `false` for is dropped; an error keeps it, for the
        // Run to decide.
        let mut keep = vec![true; from.len()];
        for part in parts {
            for (k, value) in keep.iter_mut().zip(eval_node_bools(part, &points)) {
                *k &= value != Some(false);
            }
        }
        let kept = from
            .into_iter()
            .zip(keep)
            .filter_map(|(i, k)| k.then_some(i))
            .collect();
        Some((list, kept))
    }
}

/// What a macro's variable is bound to, for [`false_coordinate_tests`].
#[derive(Clone)]
enum Bound {
    /// An entry of a list of legs: `<var>.matrix.<name>` is a coordinate.
    Entry(ListName),
    /// One leg's value of a dimension: the variable of a macro over
    /// `map(v, v.matrix.<name>)` of a list.
    Coordinate(ListName, String),
}

/// The tests that compare or match a value, each a leaf of a condition.
const TESTS: [&str; 11] = [
    operators::EQUALS,
    operators::NOT_EQUALS,
    operators::IN,
    operators::LESS,
    operators::LESS_EQUALS,
    operators::GREATER,
    operators::GREATER_EQUALS,
    "startsWith",
    "endsWith",
    "matches",
    "contains",
];

/// Each test of `expr` that reads nothing but the coordinates of one list's
/// legs, through `<v>.matrix.<name>` or a variable over
/// `map(v, v.matrix.<name>)`, and literals, and is `false` for every leg as
/// the Pipeline compiled them: by the list. Such a test is a mistyped value
/// (`!i.matrix.phase.startsWith('hed') || ...` holds whatever the leg did).
/// `'<text>' in map(v, v.matrix.<name>)` is one when no leg has the text. A
/// comparison of `<v>.matrix.<name>` with literals is left to the read
/// checks, which name the value. Each leg a test is evaluated for spends
/// one of `budget`, as for [`empty_filters`].
pub(crate) fn false_coordinate_tests(
    expr: &str,
    legs: &BTreeMap<String, Vec<Coordinate>>,
    budget: &mut usize,
) -> Result<Vec<ListName>, PipelineError> {
    if legs.is_empty() {
        return Ok(Vec::new());
    }
    with_ast(expr, |ast| {
        let mut walk = TestWalk {
            legs,
            budget: &mut *budget,
            out: Vec::new(),
        };
        walk.walk(ast, &BTreeMap::new());
        walk.out
    })
}

/// The walk of [`false_coordinate_tests`].
struct TestWalk<'l, 'b> {
    legs: &'l BTreeMap<String, Vec<Coordinate>>,
    budget: &'b mut usize,
    out: Vec<ListName>,
}

impl TestWalk<'_, '_> {
    fn walk(&mut self, e: &IdedExpr, bound: &BTreeMap<String, Bound>) {
        match &e.expr {
            Expr::Comprehension(c) => {
                self.walk(&c.iter_range, bound);
                self.walk(&c.accu_init, bound);
                let mut inner = bound.clone();
                inner.remove(&c.accu_var);
                inner.remove(&c.iter_var);
                if let Some(v) = &c.iter_var2 {
                    inner.remove(v);
                } else if let Some(list) = list_range(&c.iter_range) {
                    inner.insert(c.iter_var.clone(), Bound::Entry(list));
                } else if let Some((list, dim)) = coordinate_map(&c.iter_range) {
                    inner.insert(c.iter_var.clone(), Bound::Coordinate(list, dim));
                }
                for part in [&c.loop_cond, &c.loop_step, &c.result] {
                    self.walk(part, &inner);
                }
            }
            Expr::Call(c) => {
                if TESTS.contains(&c.func_name.as_str()) {
                    self.test(e, c, bound);
                }
                if let Some(t) = &c.target {
                    self.walk(t, bound);
                }
                c.args.iter().for_each(|a| self.walk(a, bound));
            }
            Expr::Select(s) => self.walk(&s.operand, bound),
            Expr::List(l) => l.elements.iter().for_each(|x| self.walk(x, bound)),
            Expr::Map(m) => m
                .entries
                .iter()
                .for_each(|x| self.walk_entry(&x.expr, bound)),
            Expr::Struct(st) => st
                .entries
                .iter()
                .for_each(|x| self.walk_entry(&x.expr, bound)),
            Expr::Ident(_) | Expr::Literal(_) | Expr::Unspecified => {}
        }
    }

    fn walk_entry(&mut self, e: &EntryExpr, bound: &BTreeMap<String, Bound>) {
        match e {
            EntryExpr::StructField(f) => self.walk(&f.value, bound),
            EntryExpr::MapEntry(m) => {
                self.walk(&m.key, bound);
                self.walk(&m.value, bound);
            }
        }
    }

    /// Record `c`'s list when test `e` is `false` for every leg.
    fn test(
        &mut self,
        e: &IdedExpr,
        c: &::cel::common::ast::CallExpr,
        bound: &BTreeMap<String, Bound>,
    ) {
        // `'<text>' in` what a map of one dimension returns.
        if let (operators::IN, None, [x, of]) = (c.func_name.as_str(), &c.target, c.args.as_slice())
        {
            if let (Some(text), Some((list, dim))) = (text_literal(x), coordinate_map(of)) {
                let has = self.legs.get(&list.path()).is_none_or(|legs| {
                    legs.is_empty() || legs.iter().any(|l| l.get(&dim) == Some(&text))
                });
                if !has {
                    self.found(list);
                }
                return;
            }
        }
        if compares_entry_coordinate(c, bound) {
            return;
        }
        let mut reads = Vec::new();
        read_walk(e, &mut reads);
        let mut list: Option<&ListName> = None;
        for r in &reads {
            let this = match bound.get(&r.var) {
                Some(Bound::Entry(l))
                    if r.first.as_deref() == Some("matrix") && r.second.is_some() =>
                {
                    l
                }
                Some(Bound::Coordinate(l, _)) if r.first.is_none() => l,
                _ => return,
            };
            if list.is_some_and(|l| l != this) {
                return;
            }
            list = Some(this);
        }
        let Some(list) = list.cloned() else {
            return;
        };
        // Two variables over the list may stand for two different legs
        // (`j.matrix.arch != i.matrix.arch`): only a test of one leg is
        // decided here, the rest by the Run.
        let vars: std::collections::BTreeSet<&String> = reads.iter().map(|r| &r.var).collect();
        if vars.len() != 1 {
            return;
        }
        let Some(legs) = self.legs.get(&list.path()) else {
            return;
        };
        if legs.is_empty() || *self.budget < legs.len() {
            return;
        }
        *self.budget -= legs.len();
        let points: Vec<Vec<(String, serde_json::Value)>> = legs
            .iter()
            .map(|coord| {
                vars.iter()
                    .map(|v| {
                        let value = match &bound[*v] {
                            Bound::Entry(_) => serde_json::json!({ "matrix": coord }),
                            Bound::Coordinate(_, dim) => serde_json::json!(coord.get(dim)),
                        };
                        (v.to_string(), value)
                    })
                    .collect()
            })
            .collect();
        if eval_node_bools(e, &points)
            .iter()
            .all(|v| *v == Some(false))
        {
            self.found(list);
        }
    }

    fn found(&mut self, list: ListName) {
        if !self.out.contains(&list) {
            self.out.push(list);
        }
    }
}

/// A comparison of a leg's coordinate, `<var>.matrix.<name>`, with a value
/// read from outside the list (`inputs.env`, `outputs.choose.env`,
/// `event`, the reader's own `matrix`), in the body of `all`, `exists`,
/// `exists_one` or `map` over a list of matrix legs
/// ([`outside_comparisons`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutsideComparison {
    /// The list the variable ranges over.
    pub list: ListName,
    /// The variable, as written.
    pub var: String,
    /// The dimension it reads.
    pub name: String,
}

/// Each comparison of `expr` of a leg's coordinate with a value read from
/// outside the list, in a macro over a list of matrix legs that is not a
/// `filter`. When the value matches no leg, `all(i, i.matrix.env !=
/// inputs.env || ...)` holds whatever the legs did, and neither the compile
/// nor the Run can tell; inside `filter(...)` the Run sees the filter keep
/// no leg and the condition is not met ([`empty_filter_at_run`]). A
/// comparison with a literal is checked against the legs by
/// [`loop_reads`]; one with another macro's variable (`j.matrix.env`, `p`
/// of `map(v, v.matrix.env).exists(p, ...)`) compares legs with legs.
pub(crate) fn outside_comparisons(expr: &str) -> Result<Vec<OutsideComparison>, PipelineError> {
    with_ast(expr, |ast| {
        let mut out = Vec::new();
        outside_walk(ast, &BTreeMap::new(), &mut out);
        out
    })
}

/// What a macro's variable is bound to, for [`outside_comparisons`].
#[derive(Clone)]
enum MacroVar {
    /// An entry of a list of legs, and whether the macro is a `filter`.
    Entry { list: ListName, filter: bool },
    /// Anything else a macro binds: its accumulator, an element of another
    /// list.
    Other,
}

/// The walk of [`outside_comparisons`].
fn outside_walk(
    e: &IdedExpr,
    bound: &BTreeMap<String, MacroVar>,
    out: &mut Vec<OutsideComparison>,
) {
    match &e.expr {
        Expr::Comprehension(c) => {
            outside_walk(&c.iter_range, bound, out);
            outside_walk(&c.accu_init, bound, out);
            let mut inner = bound.clone();
            inner.insert(c.accu_var.clone(), MacroVar::Other);
            let var = match (&c.iter_var2, list_range(&c.iter_range)) {
                (None, Some(list)) => MacroVar::Entry {
                    list,
                    filter: filter_condition(c).is_some(),
                },
                _ => MacroVar::Other,
            };
            inner.insert(c.iter_var.clone(), var);
            if let Some(v) = &c.iter_var2 {
                inner.insert(v.clone(), MacroVar::Other);
            }
            for part in [&c.loop_cond, &c.loop_step, &c.result] {
                outside_walk(part, &inner, out);
            }
        }
        Expr::Call(c) => {
            if TESTS.contains(&c.func_name.as_str()) {
                let operands: Vec<&IdedExpr> =
                    c.target.as_deref().into_iter().chain(&c.args).collect();
                for (n, a) in operands.iter().enumerate() {
                    let Some(found) = entry_coordinate(a, bound) else {
                        continue;
                    };
                    let outside = operands
                        .iter()
                        .enumerate()
                        .any(|(m, b)| m != n && reads_outside(b, bound));
                    if outside && !out.contains(&found) {
                        out.push(found);
                    }
                }
            }
            if let Some(t) = &c.target {
                outside_walk(t, bound, out);
            }
            c.args.iter().for_each(|a| outside_walk(a, bound, out));
        }
        Expr::Select(s) => outside_walk(&s.operand, bound, out),
        Expr::List(l) => l.elements.iter().for_each(|x| outside_walk(x, bound, out)),
        Expr::Map(m) => m.entries.iter().for_each(|x| match &x.expr {
            EntryExpr::StructField(f) => outside_walk(&f.value, bound, out),
            EntryExpr::MapEntry(m) => {
                outside_walk(&m.key, bound, out);
                outside_walk(&m.value, bound, out);
            }
        }),
        Expr::Struct(st) => st.entries.iter().for_each(|x| match &x.expr {
            EntryExpr::StructField(f) => outside_walk(&f.value, bound, out),
            EntryExpr::MapEntry(m) => {
                outside_walk(&m.key, bound, out);
                outside_walk(&m.value, bound, out);
            }
        }),
        Expr::Ident(_) | Expr::Literal(_) | Expr::Unspecified => {}
    }
}

/// The coordinate `<var>.matrix.<name>` that operand `e` reads, `var` an
/// entry of a list in a macro that is not a `filter`.
fn entry_coordinate(e: &IdedExpr, bound: &BTreeMap<String, MacroVar>) -> Option<OutsideComparison> {
    let mut reads = Vec::new();
    read_walk(e, &mut reads);
    reads.into_iter().find_map(|r| match bound.get(&r.var) {
        Some(MacroVar::Entry {
            list,
            filter: false,
        }) if r.first.as_deref() == Some("matrix") => Some(OutsideComparison {
            list: list.clone(),
            name: r.second?,
            var: r.var,
        }),
        _ => None,
    })
}

/// Whether `e` reads a variable no macro binds (`inputs`, `outputs`,
/// `event`, `run`, `matrix`), other than a list of legs it ranges over
/// (`run.steps.plan.map(j, j.matrix.env)` is the legs, not a value from
/// outside them).
fn reads_outside(e: &IdedExpr, bound: &BTreeMap<String, MacroVar>) -> bool {
    match &e.expr {
        Expr::Ident(name) => !bound.contains_key(name.trim_start_matches('.')),
        Expr::Select(s) => reads_outside(&s.operand, bound),
        Expr::Comprehension(c) => {
            let mut inner = bound.clone();
            for v in [Some(&c.accu_var), Some(&c.iter_var), c.iter_var2.as_ref()]
                .into_iter()
                .flatten()
            {
                inner.insert(v.clone(), MacroVar::Other);
            }
            // A list of legs it ranges over is not read from outside them.
            let range = named_list(&c.iter_range).is_none() && reads_outside(&c.iter_range, bound);
            range
                || reads_outside(&c.accu_init, bound)
                || [&c.loop_cond, &c.loop_step, &c.result]
                    .into_iter()
                    .any(|p| reads_outside(p, &inner))
        }
        Expr::Call(c) => c
            .target
            .as_deref()
            .into_iter()
            .chain(&c.args)
            .any(|x| reads_outside(x, bound)),
        Expr::List(l) => l.elements.iter().any(|x| reads_outside(x, bound)),
        Expr::Map(m) => m.entries.iter().any(|x| match &x.expr {
            EntryExpr::StructField(f) => reads_outside(&f.value, bound),
            EntryExpr::MapEntry(m) => {
                reads_outside(&m.key, bound) || reads_outside(&m.value, bound)
            }
        }),
        Expr::Struct(st) => st.entries.iter().any(|x| match &x.expr {
            EntryExpr::StructField(f) => reads_outside(&f.value, bound),
            EntryExpr::MapEntry(m) => {
                reads_outside(&m.key, bound) || reads_outside(&m.value, bound)
            }
        }),
        Expr::Literal(_) | Expr::Unspecified => false,
    }
}

/// Whether `c` compares `<v>.matrix.<name>`, `v` an entry of a list, with
/// a literal (`==`, `!=`) or is in a list of literals (`in`): the read
/// checks report a value no leg has, naming it.
fn compares_entry_coordinate(
    c: &::cel::common::ast::CallExpr,
    bound: &BTreeMap<String, Bound>,
) -> bool {
    let coordinate = |e: &IdedExpr| {
        let Some((operand, Some(_), _)) = member_of(e) else {
            return false;
        };
        let Some((var, part, _)) = member_of(operand) else {
            return false;
        };
        matches!((&var.expr, part.as_deref()), (Expr::Ident(v), Some("matrix"))
            if matches!(bound.get(v), Some(Bound::Entry(_))))
    };
    let scalar = |e: &IdedExpr| matches!(e.expr, Expr::Literal(_));
    let literals = |e: &IdedExpr| matches!(&e.expr, Expr::List(l) if l.elements.iter().all(|x| matches!(x.expr, Expr::Literal(_))));
    // Exactly the comparisons `compared_coordinate` reports.
    match (c.func_name.as_str(), &c.target, c.args.as_slice()) {
        (operators::EQUALS | operators::NOT_EQUALS, None, [a, b]) => {
            (coordinate(a) && scalar(b)) || (scalar(a) && coordinate(b))
        }
        (operators::IN, None, [a, b]) => coordinate(a) && literals(b),
        _ => false,
    }
}

/// The text of `e` when it is a string literal.
fn text_literal(e: &IdedExpr) -> Option<String> {
    match &e.expr {
        Expr::Literal(LiteralValue::String(s)) => Some(s.inner().to_string()),
        _ => None,
    }
}

/// The list and the dimension when `e` is `map(v, v.matrix.<name>)` of a
/// list of legs (or a `filter` of one), or a `filter` of such a map: what
/// it returns are coordinates of that dimension.
fn coordinate_map(e: &IdedExpr) -> Option<(ListName, String)> {
    let Expr::Comprehension(c) = &e.expr else {
        return None;
    };
    if c.iter_var2.is_some() {
        return None;
    }
    if filter_condition(c).is_some() {
        return coordinate_map(&c.iter_range);
    }
    let list = list_range(&c.iter_range)?;
    // A map's step is `@result + [<transform>]`.
    let Expr::Call(step) = &c.loop_step.expr else {
        return None;
    };
    let [_, item] = step.args.as_slice() else {
        return None;
    };
    let Expr::List(item) = &item.expr else {
        return None;
    };
    let [transform] = item.elements.as_slice() else {
        return None;
    };
    let (operand, dim, _) = member_of(transform)?;
    let (var, part, _) = member_of(operand)?;
    match (&var.expr, part.as_deref()) {
        (Expr::Ident(v), Some("matrix"))
            if *v == c.iter_var && step.func_name == operators::ADD =>
        {
            Some((list, dim?))
        }
        _ => None,
    }
}

/// The parts of filter condition `cond` that read nothing but
/// `<var>.matrix.<name>` and the variables of `fixed`, so their value for
/// a leg is known from its coordinate: `cond` itself, or the conjuncts of
/// a top-level `&&` that do. Empty when no part does.
fn coordinate_parts<'e>(
    cond: &'e IdedExpr,
    var: &str,
    fixed: &serde_json::Map<String, serde_json::Value>,
) -> Vec<&'e IdedExpr> {
    let mut reads = Vec::new();
    read_walk(cond, &mut reads);
    let known = |r: &crate::cel::Read| {
        (r.var == var && r.first.as_deref() == Some("matrix") && r.second.is_some())
            || (r.var != var && fixed.contains_key(&r.var))
    };
    if !reads.is_empty() && reads.iter().all(known) {
        return vec![cond];
    }
    match &cond.expr {
        Expr::Call(c) if c.func_name == operators::LOGICAL_AND && c.target.is_none() => c
            .args
            .iter()
            .flat_map(|a| coordinate_parts(a, var, fixed))
            .collect(),
        _ => Vec::new(),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A filter is decided only while the compile's budget of leg
    /// evaluations lasts; past it, it is left to the Run.
    #[test]
    fn a_filter_is_decided_only_within_its_budget() {
        let leg = |phase: &str| Coordinate::from([("phase".to_string(), phase.to_string())]);
        let legs = BTreeMap::from([("run.steps.plan".to_string(), vec![leg("base"), leg("app")])]);
        let expr =
            "run.steps.plan.filter(i, i.matrix.phase == 'hed').all(j, j.status == 'succeeded')";
        let mut budget = 2;
        assert_eq!(
            empty_filters(expr, &legs, &mut budget).unwrap(),
            [ListName {
                name: "plan".to_string(),
                run: true,
            }]
        );
        assert_eq!(budget, 0, "each leg is evaluated once");
        let mut short = 1;
        assert!(empty_filters(expr, &legs, &mut short).unwrap().is_empty());
        assert_eq!(short, 1);
    }

    /// A chain of filters decides each filter once, from the legs the one
    /// before it kept.
    #[test]
    fn a_chain_of_filters_is_decided_once_per_filter() {
        let leg = |phase: &str| Coordinate::from([("phase".to_string(), phase.to_string())]);
        let legs = BTreeMap::from([("outputs.plan".to_string(), vec![leg("base"), leg("app")])]);
        let expr = "size(outputs.plan.filter(i, i.matrix.phase == 'base')\
                    .filter(j, j.matrix.phase == 'app')) == 0";
        let mut budget = 100;
        assert_eq!(
            empty_filters(expr, &legs, &mut budget).unwrap(),
            [ListName {
                name: "plan".to_string(),
                run: false,
            }]
        );
        // Two legs for the first filter, the one it kept for the second.
        assert_eq!(budget, 97);
    }
}
