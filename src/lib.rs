//! Reorder the top-level functions and classes of a Python module into a
//! top-down order: public definitions first, then the remaining definitions in
//! call-graph order, so that each definition appears above the definitions
//! it references and the most deeply nested helpers come last.
//!
//! Only runs of consecutive `def`/`class` statements are reordered. Any other
//! top-level statement (imports, assignments, `if __name__ == ...`, `type`
//! aliases) is a barrier and stays where it is, so module-level code keeps
//! seeing the same definitions at the same time.
//!
//! References that Python evaluates when the definition executes (decorators,
//! base classes, metaclasses, default values, class-body statements and,
//! without `from __future__ import annotations`, annotations) are hard
//! constraints: the referenced definition, and everything it references in
//! turn, is kept above the one that uses it.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher};

use rustc_hash::{FxBuildHasher, FxHashMap};
use std::sync::OnceLock;

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{Decorator, Expr, ExprContext, Stmt, StmtClassDef, StmtFunctionDef};
use ruff_text_size::{Ranged, TextSize};

#[derive(Debug)]
pub struct Outcome {
    pub text: String,
    pub changed: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// Reorder one module. Moved text is checked structurally: every moved
/// definition is a whole set of lines starting at column 0 with nothing after
/// the statement on its last line, each reordered run lies strictly between
/// its neighbouring statements, and each replaced region keeps the same
/// non-blank lines. Together these guarantee that the output parses and that
/// every other statement is unchanged.
pub fn reorder(src: &str) -> Result<Outcome, Error> {
    reorder_with(src, false)
}

/// `reorder`, optionally also re-parsing the output and comparing every
/// statement other than a definition with the input (`full_check`).
pub fn reorder_with(src: &str, full_check: bool) -> Result<Outcome, Error> {
    let lines = Lines::new(src);
    let suite = parse(src, &lines)?;
    let ctx = Ctx { future_annotations: has_future_annotations(&suite) };
    let public_names = dunder_all(&suite);
    let units = top_level_units(&suite, &lines);

    let mut warnings = Vec::new();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for (i, j) in def_runs(&units) {
        let run = &units[i..j];
        let isolated = (i == 0 || units[i - 1].end < units[i].start)
            && (j == units.len() || units[j].start > units[j - 1].end);
        let result = if isolated {
            reorder_run(&ctx, &public_names, run, &lines)
        } else {
            Err(format!("line {}: run shares a line with another statement; run left unchanged", run[0].start + 1))
        };
        match result {
            Ok(Some(r)) => {
                if line_multiset(lines.span(r.0, r.1)) != line_multiset(&r.2) {
                    return Err(Error("internal error, moved lines differ from input".into()));
                }
                replacements.push(r)
            }
            Ok(None) => {}
            Err(w) => warnings.push(w),
        }
    }

    if replacements.is_empty() {
        return Ok(Outcome { text: src.to_string(), changed: false, warnings });
    }

    let text = apply_replacements(src, &lines, &replacements);
    if full_check {
        verify(src, &suite, &text)?;
    }
    let changed = text != src;
    Ok(Outcome { text, changed, warnings })
}

// ---------------------------------------------------------------------------
// Strict mode

/// A pair of top-level definitions in the wrong order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub kind: Kind,
    /// 1-based line of the definition that belongs higher.
    pub line: usize,
    pub name: String,
    /// The definition above it that belongs lower.
    pub above: String,
    pub above_line: usize,
    pub reason: Reason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `name` uses `above`, which is defined above it.
    CallerBelow,
    /// `name` is public and `above` is private.
    PublicBelow,
}

/// Why the normal mode does or does not fix a violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// The normal mode fixes it.
    Fixable,
    /// A statement that is not a definition (at this line) lies between them.
    Separated(usize),
    /// `above` is used, directly or through other definitions, when `name`
    /// is defined.
    DefinitionTime,
    /// Both run code when they are defined, so their order may be observable.
    SideEffects,
    /// The run they are in is left unchanged for this reason.
    RunUnchanged(String),
    /// Constraints on other definitions place them this way.
    Placement,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (name, above, line) = (&self.name, &self.above, self.above_line);
        match self.kind {
            Kind::CallerBelow => write!(f, "`{name}` uses `{above}`, which is above it (line {line})")?,
            Kind::PublicBelow => write!(f, "public `{name}` is below private `{above}` (line {line})")?,
        }
        match &self.reason {
            Reason::Fixable => write!(f, "; fixed by the normal mode"),
            Reason::Separated(l) => write!(f, "; not moved past the statement at line {l}"),
            Reason::DefinitionTime => write!(f, "; not moved: `{above}` is used when `{name}` is defined"),
            Reason::SideEffects => {
                write!(f, "; not moved: both run code when defined, so their order may be observable")
            }
            Reason::RunUnchanged(w) => write!(f, "; not moved: {w}"),
            Reason::Placement => write!(f, "; not moved: constraints on other definitions place them so"),
        }
    }
}

/// Report every pair of top-level definitions that breaks the ordering rules,
/// whether or not the normal mode can fix it: a definition below one it uses
/// (except within mutual recursion, and except a private definition using a
/// public one), and a public definition below a private one (the first
/// private definition above it). Each comes with the reason the normal mode
/// leaves it in place, if it does.
pub fn violations(src: &str) -> Result<Vec<Violation>, Error> {
    let lines = Lines::new(src);
    let suite = parse(src, &lines)?;
    let ctx = Ctx { future_annotations: has_future_annotations(&suite) };
    let public_names = dunder_all(&suite);
    let units = top_level_units(&suite, &lines);

    // All definitions in file order, with the run each belongs to.
    let mut items: Vec<Item> = Vec::new();
    let mut runs: Vec<(usize, usize, usize)> = Vec::new(); // unit range, first item
    let mut run_of: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < units.len() {
        if !units[i].is_def {
            i += 1;
            continue;
        }
        let j = (i..units.len()).find(|&k| !units[k].is_def).unwrap_or(units.len());
        runs.push((i, j, items.len()));
        for it in group_items(&units[i..j], &lines) {
            run_of.push(runs.len() - 1);
            items.push(it);
        }
        i = j;
    }
    let n = items.len();
    if n < 2 {
        return Ok(Vec::new());
    }

    // References over the whole module. A name defined twice refers to the
    // later definition.
    let mut index: FxHashMap<&str, usize> = FxHashMap::with_capacity_and_hasher(n, FxBuildHasher);
    for (k, it) in items.iter().enumerate() {
        index.insert(it.name, k);
    }
    let g = reference_graph(&ctx, &items, &index);
    let (comp, _) = tarjan(&g.calls);
    let public: Vec<bool> = items.iter().map(|it| is_public(it.name, &public_names)).collect();

    // What the normal mode does with each run.
    let mut safe_pos: Vec<usize> = (0..n).collect();
    let mut plans: Vec<Result<Option<Plan>, String>> = Vec::with_capacity(runs.len());
    for (r, &(a, b, first)) in runs.iter().enumerate() {
        let len = run_of.iter().filter(|&&x| x == r).count();
        let isolated = (a == 0 || units[a - 1].end < units[a].start)
            && (b == units.len() || units[b].start > units[b - 1].end);
        let plan = if len < 2 {
            Ok(None)
        } else if !isolated {
            Err("run shares a line with another statement".to_string())
        } else {
            plan_run(&ctx, &public_names, &units[a..b], &lines).map(Some)
        };
        if let Ok(Some(Plan { order: Some(order), .. })) = &plan {
            for (p, &k) in order.iter().enumerate() {
                safe_pos[first + k] = first + p;
            }
        }
        plans.push(plan);
    }

    let reason = |d: usize, e: usize| -> Reason {
        let (rd, re) = (run_of[d], run_of[e]);
        if safe_pos[d] < safe_pos[e] {
            return Reason::Fixable;
        }
        if rd != re {
            let barrier = units[runs[re].1].stmt.range().start();
            return Reason::Separated(lines.row(barrier) + 1);
        }
        let first = runs[rd].2;
        match &plans[rd] {
            Err(w) => {
                let w = w.split_once(": ").map_or(w.as_str(), |(_, r)| r);
                Reason::RunUnchanged(w.trim_end_matches("; run left unchanged").to_string())
            }
            Ok(Some(plan)) => match plan.constraints.path(e - first, d - first) {
                Some(true) => Reason::DefinitionTime,
                Some(false) => Reason::SideEffects,
                None => Reason::Placement,
            },
            Ok(None) => Reason::RunUnchanged("single definition".to_string()),
        }
    };
    let violation = |kind, d: usize, e: usize| Violation {
        kind,
        line: items[d].line + 1,
        name: items[d].name.to_string(),
        above: items[e].name.to_string(),
        above_line: items[e].line + 1,
        reason: reason(d, e),
    };

    let mut out = Vec::new();
    for d in 0..n {
        if public[d] {
            if let Some(e) = (0..d).find(|&e| !public[e]) {
                out.push(violation(Kind::PublicBelow, d, e));
            }
        }
        for &e in &g.calls[d] {
            if e < d && comp[e] != comp[d] && (public[e] == public[d] || public[d]) {
                out.push(violation(Kind::CallerBelow, d, e));
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Module structure

struct Ctx {
    future_annotations: bool,
}

/// A top-level statement, with any comment lines directly above it.
struct Unit<'a> {
    stmt: &'a Stmt,
    /// First line of the unit (its leading comments, if any).
    start: usize,
    /// Last line of the unit.
    end: usize,
    is_def: bool,
}

fn top_level_units<'a>(suite: &'a [Stmt], lines: &Lines) -> Vec<Unit<'a>> {
    let mut units: Vec<Unit<'a>> = Vec::with_capacity(suite.len());
    let mut next_free = 0; // first line not yet assigned to a unit
    for stmt in suite {
        let range = stmt.range();
        let start = lines.row(range.start());
        let end = lines.row(range.end() - TextSize::from(1)).max(start);

        // Lines between the previous statement and this one hold only
        // comments and blank lines. An indented comment directly after a
        // definition belongs to its body; the first other comment starts
        // this unit.
        let mut first = start;
        let mut pending = false;
        for row in next_free..start {
            let line = lines.line(row);
            let trimmed = line.trim_start();
            if trimmed.is_empty() {
                continue;
            }
            let indented = trimmed.len() < line.len();
            match units.last_mut() {
                Some(prev) if !pending && indented && prev.is_def => prev.end = row,
                _ => {
                    if !pending {
                        first = row;
                        pending = true;
                    }
                }
            }
        }
        units.push(Unit { stmt, start: first.min(start), end, is_def: is_definition(stmt) });
        next_free = end + 1;
    }
    units
}

fn is_definition(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::FunctionDef(_) | Stmt::ClassDef(_))
}

/// Index ranges of runs of at least two consecutive definitions.
fn def_runs(units: &[Unit]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < units.len() {
        if !units[i].is_def {
            i += 1;
            continue;
        }
        let j = (i..units.len()).find(|&k| !units[k].is_def).unwrap_or(units.len());
        if j - i >= 2 {
            runs.push((i, j));
        }
        i = j;
    }
    runs
}

fn def_name(stmt: &Stmt) -> &str {
    match stmt {
        Stmt::FunctionDef(f) => f.name.as_str(),
        Stmt::ClassDef(c) => c.name.as_str(),
        _ => "",
    }
}

fn has_future_annotations(suite: &[Stmt]) -> bool {
    suite.iter().any(|s| match s {
        Stmt::ImportFrom(i) => {
            i.module.as_ref().is_some_and(|m| m.as_str() == "__future__")
                && i.names.iter().any(|a| a.name.as_str() == "annotations")
        }
        _ => false,
    })
}

/// Names listed in a literal `__all__ = [...]` / `(...)`, if present.
fn dunder_all(suite: &[Stmt]) -> Option<HashSet<String>> {
    for stmt in suite {
        let (target, value) = match stmt {
            Stmt::Assign(a) if a.targets.len() == 1 => (&a.targets[0], &*a.value),
            Stmt::AnnAssign(a) => match &a.value {
                Some(v) => (&*a.target, &**v),
                None => continue,
            },
            _ => continue,
        };
        if !matches!(target, Expr::Name(n) if n.id.as_str() == "__all__") {
            continue;
        }
        let elts = match value {
            Expr::List(l) => &l.elts,
            Expr::Tuple(t) => &t.elts,
            _ => continue,
        };
        return Some(
            elts.iter()
                .filter_map(|e| match e {
                    Expr::StringLiteral(s) => Some(s.value.to_str().to_string()),
                    _ => None,
                })
                .collect(),
        );
    }
    None
}

fn is_public(name: &str, public_names: &Option<HashSet<String>>) -> bool {
    match public_names {
        Some(all) => all.contains(name),
        None => !name.starts_with('_') || (name.starts_with("__") && name.ends_with("__")),
    }
}

fn debug_enabled() -> bool {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| std::env::var_os("CALLORDER_DEBUG").is_some())
}

// ---------------------------------------------------------------------------
// Reordering one run of definitions

/// One movable item: a definition, or consecutive definitions sharing a name
/// (`@overload` stubs and their implementation).
struct Item<'a> {
    name: &'a str,
    stmts: Vec<&'a Stmt>,
    /// First line, including leading comments.
    start: usize,
    /// Line of the first `def`, `class` or decorator.
    line: usize,
    end: usize,
}

/// Consecutive definitions of one group, with same-name definitions merged.
fn group_items<'a>(run: &[Unit<'a>], lines: &Lines) -> Vec<Item<'a>> {
    let mut items: Vec<Item> = Vec::new();
    for u in run {
        let name = def_name(u.stmt);
        match items.last_mut() {
            Some(last) if last.name == name => {
                last.stmts.push(u.stmt);
                last.end = u.end;
            }
            _ => items.push(Item {
                name,
                stmts: vec![u.stmt],
                start: u.start,
                line: lines.row(u.stmt.range().start()),
                end: u.end,
            }),
        }
    }
    items
}

/// Each definition must occupy whole lines: it starts at column 0 and only a
/// comment may follow it on its last line.
fn check_whole_lines(run: &[Unit], lines: &Lines) -> Result<(), String> {
    let first_line = run[0].start + 1;
    for w in run.windows(2) {
        if w[1].start <= w[0].end {
            return Err(format!("line {first_line}: definitions share a line; run left unchanged"));
        }
    }
    for u in run {
        let range = u.stmt.range();
        let last = lines.line(u.end);
        let after = &lines.src[range.end().to_usize()..lines.starts[u.end] + last.len()];
        let rest = after.trim_start();
        if lines.starts[lines.row(range.start())] != range.start().to_usize()
            || !(rest.is_empty() || rest.starts_with('#'))
        {
            return Err(format!(
                "line {}: definition does not occupy whole lines; run left unchanged",
                u.start + 1
            ));
        }
    }
    Ok(())
}

/// References between items.
struct Graph {
    /// uses[i]: (item, offset of first reference) for every item i refers to.
    uses: Vec<Vec<(usize, usize)>>,
    calls: Vec<Vec<usize>>,
    /// eager[i]: items i refers to when its definition executes.
    eager: Vec<Vec<usize>>,
    /// Items that run code when their definition executes, in order.
    effectful: Vec<usize>,
    /// Items with a decorator that may call the item itself.
    calls_self: Vec<bool>,
}

fn reference_graph(ctx: &Ctx, items: &[Item], index: &FxHashMap<&str, usize>) -> Graph {
    let n = items.len();
    let mut g = Graph {
        uses: Vec::with_capacity(n),
        calls: Vec::with_capacity(n),
        eager: Vec::with_capacity(n),
        effectful: Vec::new(),
        calls_self: vec![false; n],
    };
    for (i, it) in items.iter().enumerate() {
        let mut all = Refs::new(index, i, false, ctx.future_annotations);
        let mut ev = Refs::new(index, i, true, ctx.future_annotations);
        for &stmt in &it.stmts {
            all.visit_stmt(stmt);
            ev.visit_stmt(stmt);
        }
        let uses = all.first_uses();
        g.calls.push(uses.iter().map(|&(j, _)| j).collect());
        g.uses.push(uses);
        g.eager.push(ev.first_uses().into_iter().map(|(j, _)| j).collect());
        if ev.effects {
            g.effectful.push(i);
        }
        g.calls_self[i] = ev.calls_self;
    }
    g
}

/// Ordering constraints: `refs[u]` lists items that must follow u because
/// they use u when defined; `effects[u]` lists items that must follow u
/// because both run code when defined.
struct Constraints {
    refs: Vec<Vec<usize>>,
    effects: Vec<Vec<usize>>,
}

impl Constraints {
    fn new(g: &Graph) -> Self {
        let n = g.calls.len();
        // A name used at definition time may be called then (a decorator, a
        // metaclass, a base class's __init_subclass__, a default value), and
        // its body may use further names. So everything reachable from a
        // definition-time reference must be defined first. A decorator may
        // also call the definition itself, so for a definition with a
        // decorator not known to be inert, its own references count too.
        let mut refs: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut seen = vec![usize::MAX; n];
        let mut stack = Vec::new();
        for i in 0..n {
            stack.extend(g.eager[i].iter().copied());
            if g.calls_self[i] {
                stack.extend(g.calls[i].iter().copied());
            }
            while let Some(j) = stack.pop() {
                if seen[j] == i {
                    continue;
                }
                seen[j] = i;
                if j != i {
                    refs[j].push(i);
                }
                stack.extend(g.calls[j].iter().copied());
            }
        }
        // Definitions that run code when they execute (registration by a
        // metaclass or decorator, for example) may observe each other's
        // order, so they keep their original relative order.
        let mut effects: Vec<Vec<usize>> = vec![Vec::new(); n];
        for w in g.effectful.windows(2) {
            effects[w[0]].push(w[1]);
        }
        Constraints { refs, effects }
    }

    fn combined(&self) -> Vec<Vec<usize>> {
        self.refs.iter().zip(&self.effects).map(|(a, b)| a.iter().chain(b).copied().collect()).collect()
    }

    /// Whether `to` must follow `from`, and whether only definition-time
    /// references (no side-effect ordering) are needed to show it.
    fn path(&self, from: usize, to: usize) -> Option<bool> {
        let reach = |edges: &dyn Fn(usize) -> Vec<usize>| {
            let mut seen = vec![false; self.refs.len()];
            let mut stack = vec![from];
            while let Some(u) = stack.pop() {
                if u == to {
                    return true;
                }
                if !std::mem::replace(&mut seen[u], true) {
                    stack.extend(edges(u));
                }
            }
            false
        };
        if reach(&|u| self.refs[u].clone()) {
            Some(true)
        } else if reach(&|u| self.refs[u].iter().chain(&self.effects[u]).copied().collect()) {
            Some(false)
        } else {
            None
        }
    }
}

/// The safe order of one run: its items, the new order (None if unchanged)
/// and the constraints that produced it.
struct Plan<'a> {
    items: Vec<Item<'a>>,
    order: Option<Vec<usize>>,
    constraints: Constraints,
}

fn plan_run<'a>(
    ctx: &Ctx,
    public_names: &Option<HashSet<String>>,
    run: &[Unit<'a>],
    lines: &Lines,
) -> Result<Plan<'a>, String> {
    let first_line = run[0].start + 1;
    check_whole_lines(run, lines)?;
    let items = group_items(run, lines);
    let n = items.len();

    let mut index: FxHashMap<&str, usize> = FxHashMap::with_capacity_and_hasher(n, FxBuildHasher);
    for (i, it) in items.iter().enumerate() {
        if index.insert(it.name, i).is_some() {
            return Err(format!(
                "line {first_line}: `{}` is defined more than once; run left unchanged",
                it.name
            ));
        }
    }

    let g = reference_graph(ctx, &items, &index);
    let constraints = Constraints::new(&g);
    let hard = constraints.combined();
    let depth = call_depth(&g.calls);
    let key = |i: usize| (!is_public(items[i].name, public_names), depth[i]);
    if debug_enabled() {
        eprintln!("run lines {}..={}", items[0].start + 1, items[n - 1].end + 1);
        for (i, it) in items.iter().enumerate() {
            let after: Vec<&str> = hard[i].iter().map(|&j| items[j].name).collect();
            let callees: Vec<&str> = g.calls[i].iter().map(|&j| items[j].name).collect();
            eprintln!("{} {:?} calls={callees:?} before={after:?}", it.name, key(i));
        }
    }
    let order = reading_order(n, &hard, &g.uses, key).ok_or_else(|| {
        format!("line {first_line}: circular definition-time references; run left unchanged")
    })?;
    let order = (!order.iter().copied().eq(0..n)).then_some(order);
    Ok(Plan { items, order, constraints })
}

fn reorder_run(
    ctx: &Ctx,
    public_names: &Option<HashSet<String>>,
    run: &[Unit],
    lines: &Lines,
) -> Result<Option<(usize, usize, String)>, String> {
    let plan = plan_run(ctx, public_names, run, lines)?;
    let Some(order) = plan.order else { return Ok(None) };
    let items = &plan.items;
    let sep = "\n".repeat(blank_line_gap(items));
    let mut out = String::new();
    for (k, &i) in order.iter().enumerate() {
        if k > 0 {
            out.push_str(&sep);
        }
        out.push_str(lines.span(items[i].start, items[i].end));
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(Some((items[0].start, items[items.len() - 1].end, out)))
}

/// The most common number of blank lines between items in the run (ties go
/// to the larger count).
fn blank_line_gap(items: &[Item]) -> usize {
    let mut counts: HashMap<usize, usize> = HashMap::new();
    for w in items.windows(2) {
        *counts.entry(w[1].start - w[0].end - 1).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by_key(|&(gap, count)| (count, gap))
        .map(|(gap, _)| gap)
        .unwrap_or(2)
}

// ---------------------------------------------------------------------------
// Graph algorithms

/// Longest path from a root of the call graph, with each strongly connected
/// component (mutual recursion) treated as one node.
fn call_depth(calls: &[Vec<usize>]) -> Vec<usize> {
    let (comp, n_comps) = tarjan(calls);
    // Tarjan numbers components in reverse topological order, so the highest
    // number is a source.
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); n_comps];
    for (v, &c) in comp.iter().enumerate() {
        members[c].push(v);
    }
    let mut comp_depth = vec![0usize; n_comps];
    for c in (0..n_comps).rev() {
        for &u in &members[c] {
            for &v in &calls[u] {
                let cv = comp[v];
                if cv != c {
                    comp_depth[cv] = comp_depth[cv].max(comp_depth[c] + 1);
                }
            }
        }
    }
    comp.iter().map(|&c| comp_depth[c]).collect()
}

fn tarjan(adj: &[Vec<usize>]) -> (Vec<usize>, usize) {
    struct State<'a> {
        adj: &'a [Vec<usize>],
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        comp: Vec<usize>,
        next_index: usize,
        n_comps: usize,
    }
    fn visit(s: &mut State, v: usize) {
        s.index[v] = Some(s.next_index);
        s.low[v] = s.next_index;
        s.next_index += 1;
        s.stack.push(v);
        s.on_stack[v] = true;
        for k in 0..s.adj[v].len() {
            let w = s.adj[v][k];
            match s.index[w] {
                None => {
                    visit(s, w);
                    s.low[v] = s.low[v].min(s.low[w]);
                }
                Some(iw) if s.on_stack[w] => s.low[v] = s.low[v].min(iw),
                _ => {}
            }
        }
        if Some(s.low[v]) == s.index[v] {
            loop {
                let w = s.stack.pop().unwrap();
                s.on_stack[w] = false;
                s.comp[w] = s.n_comps;
                if w == v {
                    break;
                }
            }
            s.n_comps += 1;
        }
    }
    let n = adj.len();
    let mut s = State {
        adj,
        index: vec![None; n],
        low: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        comp: vec![0; n],
        next_index: 0,
        n_comps: 0,
    };
    for v in 0..n {
        if s.index[v].is_none() {
            visit(&mut s, v);
        }
    }
    (s.comp, s.n_comps)
}

/// Topological order of `before` (u must precede each v in before[u]).
/// At each step the available item with the smallest `key` is placed; ties go
/// to the item whose first reference, reading the items already placed from
/// the top, comes first (`uses[u]` lists (item, offset) references made by u),
/// then to original order.
fn reading_order<K: Ord + Clone>(
    n: usize,
    before: &[Vec<usize>],
    uses: &[Vec<(usize, usize)>],
    key: impl Fn(usize) -> K,
) -> Option<Vec<usize>> {
    let mut indeg = vec![0usize; n];
    for vs in before {
        for &v in vs {
            indeg[v] += 1;
        }
    }

    // An item that must precede others takes the best key among them, so a
    // prerequisite of a high-priority item is placed just before it rather
    // than after unrelated items.
    let mut topo = Vec::with_capacity(n);
    let mut deg = indeg.clone();
    let mut stack: Vec<usize> = (0..n).filter(|&i| deg[i] == 0).collect();
    while let Some(u) = stack.pop() {
        topo.push(u);
        for &v in &before[u] {
            deg[v] -= 1;
            if deg[v] == 0 {
                stack.push(v);
            }
        }
    }
    if topo.len() != n {
        return None;
    }
    let mut eff: Vec<K> = (0..n).map(&key).collect();
    for &u in topo.iter().rev() {
        for &v in &before[u] {
            if eff[v] < eff[u] {
                eff[u] = eff[v].clone();
            }
        }
    }

    let mut first_use: Vec<Option<(usize, usize)>> = vec![None; n];
    let mut ready: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while !ready.is_empty() {
        let rank = |v: usize| (&eff[v], key(v), first_use[v].unwrap_or((usize::MAX, 0)), v);
        let (k, _) = ready
            .iter()
            .enumerate()
            .min_by(|a, b| rank(*a.1).cmp(&rank(*b.1)))
            .unwrap();
        let u = ready.swap_remove(k);
        let pos = order.len();
        order.push(u);
        for &(v, off) in &uses[u] {
            if first_use[v].is_none() {
                first_use[v] = Some((pos, off));
            }
        }
        for &v in &before[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                ready.push(v);
            }
        }
    }
    (order.len() == n).then_some(order)
}


// ---------------------------------------------------------------------------
// Name references

/// Collects references to the items of a run. With `eager` set it only
/// follows the parts of a definition that Python evaluates when the
/// definition statement executes.
struct Refs<'i, 'n> {
    index: &'i FxHashMap<&'n str, usize>,
    me: usize,
    eager: bool,
    future_annotations: bool,
    /// (item, byte offset of a reference), in visiting order.
    found: Vec<(usize, usize)>,
    /// Whether the definition runs code when it executes (eager mode only).
    effects: bool,
    /// Whether a decorator may call the definition itself.
    calls_self: bool,
}

impl<'i, 'n> Refs<'i, 'n> {
    fn new(index: &'i FxHashMap<&'n str, usize>, me: usize, eager: bool, future: bool) -> Self {
        Refs { index, me, eager, future_annotations: future, found: Vec::new(), effects: false, calls_self: false }
    }

    /// Each referenced item once, with the offset of its first reference.
    fn first_uses(&mut self) -> Vec<(usize, usize)> {
        let mut v = std::mem::take(&mut self.found);
        v.sort_unstable();
        v.dedup_by_key(|&mut (j, _)| j);
        v
    }

    fn lazy<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved = std::mem::replace(&mut self.eager, false);
        let r = f(self);
        self.eager = saved;
        r
    }

    fn annotation(&mut self, e: Option<&Expr>) {
        if let Some(e) = e {
            if !self.future_annotations {
                self.visit_expr(e);
            }
        }
    }

    fn decorators(&mut self, list: &[Decorator]) {
        for d in list {
            if !is_inert_decorator(&d.expression) {
                self.effects = true;
                self.calls_self = true;
            }
            self.lazy(|s| s.visit_expr(&d.expression));
        }
    }

    fn eager_function<'a>(&mut self, f: &'a StmtFunctionDef) {
        self.decorators(&f.decorator_list);
        let p = &f.parameters;
        for pd in p.posonlyargs.iter().chain(&p.args).chain(&p.kwonlyargs) {
            if let Some(d) = &pd.default {
                self.visit_expr(d);
            }
            self.annotation(pd.parameter.annotation.as_deref());
        }
        for v in [&p.vararg, &p.kwarg].into_iter().flatten() {
            self.annotation(v.annotation.as_deref());
        }
        self.annotation(f.returns.as_deref());
    }

    fn eager_class<'a>(&mut self, c: &'a StmtClassDef) {
        // A metaclass or a base class's __init_subclass__ may run code.
        self.effects |=
            c.arguments.as_ref().is_some_and(|a| !a.args.is_empty() || !a.keywords.is_empty());
        self.decorators(&c.decorator_list);
        if let Some(args) = &c.arguments {
            self.visit_arguments(args);
        }
        for stmt in &c.body {
            self.visit_stmt(stmt);
        }
    }
}

/// Standard decorators that neither call the decorated object nor register
/// it anywhere when the definition executes.
fn is_inert_decorator(expr: &Expr) -> bool {
    let target = match expr {
        Expr::Call(c) => &*c.func,
        e => e,
    };
    let name = match target {
        Expr::Name(n) => n.id.as_str(),
        Expr::Attribute(a) => a.attr.as_str(),
        _ => return false,
    };
    matches!(
        name,
        "overload" | "override" | "final" | "property" | "cached_property" | "setter"
            | "getter" | "deleter" | "staticmethod" | "classmethod" | "abstractmethod"
            | "cache" | "lru_cache" | "wraps" | "dataclass" | "total_ordering"
            | "contextmanager" | "asynccontextmanager" | "runtime_checkable" | "fixture"
            | "no_type_check" | "deprecated"
    )
}

impl<'a> Visitor<'a> for Refs<'_, '_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if !self.eager {
            return visitor::walk_stmt(self, stmt);
        }
        match stmt {
            Stmt::FunctionDef(f) => self.eager_function(f),
            Stmt::ClassDef(c) => self.eager_class(c),
            Stmt::AnnAssign(a) => {
                self.visit_expr(&a.target);
                if let Some(v) = &a.value {
                    self.visit_expr(v);
                }
                self.annotation(Some(&a.annotation));
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Name(n) => {
                if n.ctx == ExprContext::Load {
                    if let Some(&j) = self.index.get(n.id.as_str()) {
                        if j != self.me {
                            self.found.push((j, n.range.start().to_usize()));
                        }
                    }
                }
            }
            Expr::Lambda(_) if self.eager => {}
            Expr::Call(_) if self.eager => {
                self.effects = true;
                visitor::walk_expr(self, expr);
            }
            _ => visitor::walk_expr(self, expr),
        }
    }
}

// ---------------------------------------------------------------------------
// Text handling

/// Line boundaries of the source; lines keep their terminators.
struct Lines<'s> {
    src: &'s str,
    starts: Vec<usize>,
}

impl<'s> Lines<'s> {
    fn new(src: &'s str) -> Self {
        let mut starts = Vec::with_capacity(src.len() / 32);
        starts.push(0);
        starts.extend(src.bytes().enumerate().filter(|&(_, b)| b == b'\n').map(|(i, _)| i + 1));
        if starts.last() == Some(&src.len()) && src.len() > 0 {
            starts.pop();
        }
        Lines { src, starts }
    }

    fn len(&self) -> usize {
        if self.src.is_empty() { 0 } else { self.starts.len() }
    }

    fn row(&self, offset: TextSize) -> usize {
        self.starts.partition_point(|&s| s <= offset.to_usize()) - 1
    }

    /// Lines `first..=last` as one slice.
    fn span(&self, first: usize, last: usize) -> &'s str {
        let end = self.starts.get(last + 1).copied().unwrap_or(self.src.len());
        &self.src[self.starts[first]..end]
    }

    fn line(&self, row: usize) -> &'s str {
        self.span(row, row)
    }
}

fn parse(src: &str, lines: &Lines) -> Result<Vec<Stmt>, Error> {
    match ruff_python_parser::parse_module(src) {
        Ok(parsed) => Ok(parsed.into_suite().into_iter().collect()),
        Err(e) => {
            let line = lines.row(e.location.start()) + 1;
            Err(Error(format!("syntax error near line {line}: {}; file left unchanged", e.error)))
        }
    }
}

fn apply_replacements(src: &str, lines: &Lines, reps: &[(usize, usize, String)]) -> String {
    let mut out = String::with_capacity(src.len() + 64);
    let mut row = 0;
    for (start, end, text) in reps {
        if *start > row {
            out.push_str(lines.span(row, start - 1));
        }
        out.push_str(text);
        row = end + 1;
    }
    if row < lines.len() {
        out.push_str(lines.span(row, lines.len() - 1));
    }
    if !src.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

/// The output must parse and keep every statement other than a definition
/// unchanged and in the same order.
fn verify(before: &str, before_suite: &[Stmt], after: &str) -> Result<(), Error> {
    let after_suite = ruff_python_parser::parse_module(after)
        .map_err(|e| Error(format!("internal error, output does not parse: {}", e.error)))?
        .into_suite();
    fn fixed<'s>(suite: &'s [Stmt], src: &'s str) -> impl Iterator<Item = &'s str> {
        suite.iter().filter(|s| !is_definition(s)).map(move |s| &src[s.range()])
    }
    if !fixed(before_suite, before).eq(fixed(&after_suite, after)) {
        return Err(Error("internal error, non-definition statements moved".into()));
    }
    Ok(())
}

/// An order-independent digest of the non-blank lines: their count and the
/// wrapping sum of their hashes.
fn line_multiset(s: &str) -> (usize, u64) {
    let mut n = 0;
    let mut sum = 0u64;
    for l in s.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
        let mut h = FxBuildHasher.build_hasher();
        l.hash(&mut h);
        sum = sum.wrapping_add(h.finish());
        n += 1;
    }
    (n, sum)
}
