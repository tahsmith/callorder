//! Reorder the top-level functions and classes of a Python module into a
//! "pyramid": public definitions first, then the remaining definitions in
//! call-graph order, so that each definition appears above the definitions
//! it references and the most deeply nested helpers come last.
//!
//! Only runs of consecutive `def`/`class` statements are reordered. Any other
//! top-level statement (imports, assignments, `if __name__ == ...`, `type`
//! aliases) is a barrier and stays where it is, so module-level code keeps
//! seeing the same definitions at the same time.
//!
//! References that Python evaluates when the definition executes (decorators,
//! base classes, default values, class-body statements and, without
//! `from __future__ import annotations`, annotations) are hard constraints:
//! the referenced definition is kept above the one that uses it.

use std::collections::{BTreeSet, HashMap, HashSet};
use tree_sitter::{Node, Parser};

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

pub fn reorder(src: &str) -> Result<Outcome, Error> {
    let tree = parse(src)?;
    let root = tree.root_node();
    let ctx = Ctx {
        src,
        future_annotations: has_future_annotations(root, src),
    };
    let public_names = dunder_all(root, src);
    let units = top_level_units(root);
    let lines = split_lines(src);

    let mut warnings = Vec::new();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for run in def_runs(&units) {
        match reorder_run(&ctx, &public_names, run, &lines) {
            Ok(Some(r)) => replacements.push(r),
            Ok(None) => {}
            Err(w) => warnings.push(w),
        }
    }

    if replacements.is_empty() {
        return Ok(Outcome { text: src.to_string(), changed: false, warnings });
    }

    let text = apply_replacements(src, &lines, &replacements);
    verify(src, &text)?;
    let changed = text != src;
    Ok(Outcome { text, changed, warnings })
}

// ---------------------------------------------------------------------------
// Module structure

struct Ctx<'a> {
    src: &'a str,
    future_annotations: bool,
}

/// A top-level statement, with any comment lines directly above it.
#[derive(Clone, Copy)]
struct Unit<'t> {
    node: Node<'t>,
    /// First line of the unit (its leading comments, if any).
    start: usize,
    /// Last line of the unit.
    end: usize,
    is_def: bool,
}

fn top_level_units<'t>(root: Node<'t>) -> Vec<Unit<'t>> {
    let mut units: Vec<Unit<'t>> = Vec::new();
    let mut pending_comment_start: Option<usize> = None;
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        let start = child.start_position().row;
        let end = last_row(child);
        if child.kind() == "comment" {
            // A comment on the same line as the previous statement trails it.
            if pending_comment_start.is_none() && units.last().is_some_and(|u| u.end == start) {
                continue;
            }
            // An indented comment after a definition belongs to its body.
            if child.start_position().column > 0 && pending_comment_start.is_none() {
                if let Some(prev) = units.last_mut() {
                    if prev.is_def {
                        prev.end = prev.end.max(end);
                        continue;
                    }
                }
            }
            pending_comment_start.get_or_insert(start);
            continue;
        }
        let first = pending_comment_start.take().unwrap_or(start);
        units.push(Unit {
            node: child,
            start: first,
            end,
            is_def: is_definition(child),
        });
    }
    units
}

fn last_row(node: Node) -> usize {
    let p = node.end_position();
    if p.column == 0 && p.row > node.start_position().row {
        p.row - 1
    } else {
        p.row
    }
}

fn is_definition(node: Node) -> bool {
    matches!(
        node.kind(),
        "function_definition" | "class_definition" | "decorated_definition"
    )
}

fn def_runs<'a, 't>(units: &'a [Unit<'t>]) -> Vec<&'a [Unit<'t>]> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < units.len() {
        if !units[i].is_def {
            i += 1;
            continue;
        }
        let j = (i..units.len()).find(|&k| !units[k].is_def).unwrap_or(units.len());
        if j - i >= 2 {
            runs.push(&units[i..j]);
        }
        i = j;
    }
    runs
}

fn def_name<'s>(node: Node, src: &'s str) -> Option<&'s str> {
    let def = if node.kind() == "decorated_definition" {
        node.child_by_field_name("definition")?
    } else {
        node
    };
    def.child_by_field_name("name")?.utf8_text(src.as_bytes()).ok()
}

fn has_future_annotations(root: Node, src: &str) -> bool {
    let mut cursor = root.walk();
    let found = root.named_children(&mut cursor).any(|c| {
        c.kind() == "future_import_statement"
            && c.utf8_text(src.as_bytes()).is_ok_and(|t| t.contains("annotations"))
    });
    found
}

/// Names listed in a literal `__all__ = [...]` / `(...)`, if present.
fn dunder_all(root: Node, src: &str) -> Option<HashSet<String>> {
    let mut cursor = root.walk();
    for stmt in root.named_children(&mut cursor) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(assign) = stmt.named_child(0) else { continue };
        if assign.kind() != "assignment" {
            continue;
        }
        let (Some(left), Some(right)) =
            (assign.child_by_field_name("left"), assign.child_by_field_name("right"))
        else {
            continue;
        };
        if left.utf8_text(src.as_bytes()).ok() != Some("__all__") {
            continue;
        }
        if !matches!(right.kind(), "list" | "tuple") {
            continue;
        }
        let mut names = HashSet::new();
        let mut c2 = right.walk();
        for item in right.named_children(&mut c2) {
            if item.kind() != "string" {
                continue;
            }
            let mut c3 = item.walk();
            for part in item.named_children(&mut c3) {
                if part.kind() == "string_content" {
                    if let Ok(t) = part.utf8_text(src.as_bytes()) {
                        names.insert(t.to_string());
                    }
                }
            }
        }
        return Some(names);
    }
    None
}

fn is_public(name: &str, public_names: &Option<HashSet<String>>) -> bool {
    match public_names {
        Some(all) => all.contains(name),
        None => !name.starts_with('_') || (name.starts_with("__") && name.ends_with("__")),
    }
}

// ---------------------------------------------------------------------------
// Reordering one run of definitions

/// One movable item: a definition, or consecutive definitions sharing a name
/// (`@overload` stubs and their implementation).
struct Item<'t> {
    name: String,
    nodes: Vec<Node<'t>>,
    start: usize,
    end: usize,
}

fn reorder_run(
    ctx: &Ctx,
    public_names: &Option<HashSet<String>>,
    run: &[Unit],
    lines: &[&str],
) -> Result<Option<(usize, usize, String)>, String> {
    let first_line = run[0].start + 1;

    // Statements sharing a line cannot be moved line by line.
    for w in run.windows(2) {
        if w[1].start <= w[0].end {
            return Err(format!("line {first_line}: definitions share a line; run left unchanged"));
        }
    }

    let mut items: Vec<Item> = Vec::new();
    for u in run {
        let name = def_name(u.node, ctx.src)
            .ok_or_else(|| format!("line {}: unnamed definition", u.start + 1))?
            .to_string();
        match items.last_mut() {
            Some(last) if last.name == name => {
                last.nodes.push(u.node);
                last.end = u.end;
            }
            _ => items.push(Item { name, nodes: vec![u.node], start: u.start, end: u.end }),
        }
    }
    if items.len() < 2 {
        return Ok(None);
    }

    let mut index: HashMap<&str, usize> = HashMap::new();
    for (i, it) in items.iter().enumerate() {
        if index.insert(it.name.as_str(), i).is_some() {
            return Err(format!(
                "line {first_line}: `{}` is defined more than once; run left unchanged",
                it.name
            ));
        }
    }

    // Soft edges: caller -> callee (any reference). Hard edges: dep -> user
    // (reference evaluated at definition time).
    let n = items.len();
    let mut calls: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut hard: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, it) in items.iter().enumerate() {
        let mut all = HashSet::new();
        let mut eager = HashSet::new();
        for &node in &it.nodes {
            all_refs(ctx, node, &mut all);
            eager_refs(ctx, node, &mut eager);
        }
        calls[i] = targets(&all, &index, i);
        for j in targets(&eager, &index, i) {
            hard[j].push(i);
        }
    }

    let depth = call_depth(&calls);
    let key = |i: usize| (!is_public(&items[i].name, public_names), depth[i], i);
    if std::env::var_os("PYRAMID_DEBUG").is_some() {
        eprintln!("run lines {}..={}", items[0].start + 1, items[n - 1].end + 1);
        for (i, it) in items.iter().enumerate() {
            let hard_after: Vec<&str> = hard[i].iter().map(|&j| items[j].name.as_str()).collect();
            let callees: Vec<&str> = calls[i].iter().map(|&j| items[j].name.as_str()).collect();
            eprintln!("{} {:?} calls={callees:?} before={hard_after:?}", it.name, key(i));
        }
    }
    let order = constrained_order(n, &hard, key).ok_or_else(|| {
        format!("line {first_line}: circular definition-time references; run left unchanged")
    })?;

    if order.iter().copied().eq(0..n) {
        return Ok(None);
    }

    let sep = "\n".repeat(blank_line_gap(&items));
    let mut out = String::new();
    for (k, &i) in order.iter().enumerate() {
        if k > 0 {
            out.push_str(&sep);
        }
        for line in &lines[items[i].start..=items[i].end] {
            out.push_str(line);
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(Some((items[0].start, items[n - 1].end, out)))
}

fn targets(refs: &HashSet<String>, index: &HashMap<&str, usize>, me: usize) -> Vec<usize> {
    let mut v: Vec<usize> = refs
        .iter()
        .filter_map(|r| index.get(r.as_str()).copied())
        .filter(|&j| j != me)
        .collect();
    v.sort_unstable();
    v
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

/// Topological order of `before` (u must precede each v in before[u]),
/// choosing the smallest key among the available items at each step.
fn constrained_order<K: Ord>(
    n: usize,
    before: &[Vec<usize>],
    key: impl Fn(usize) -> K,
) -> Option<Vec<usize>> {
    let mut indeg = vec![0usize; n];
    for vs in before {
        for &v in vs {
            indeg[v] += 1;
        }
    }
    let mut ready: BTreeSet<(K, usize)> =
        (0..n).filter(|&i| indeg[i] == 0).map(|i| (key(i), i)).collect();
    let mut order = Vec::with_capacity(n);
    while let Some((_, u)) = ready.pop_first() {
        order.push(u);
        for &v in &before[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                ready.insert((key(v), v));
            }
        }
    }
    (order.len() == n).then_some(order)
}

// ---------------------------------------------------------------------------
// Name references

/// Every name the definition refers to, at any depth.
fn all_refs(ctx: &Ctx, node: Node, out: &mut HashSet<String>) {
    match node.kind() {
        "import_statement" | "import_from_statement" | "future_import_statement" => {}
        "identifier" => add_ref(ctx, node, out),
        _ => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                all_refs(ctx, child, out);
            }
        }
    }
}

/// The names evaluated when the definition statement executes.
fn eager_refs(ctx: &Ctx, node: Node, out: &mut HashSet<String>) {
    let mut cursor = node.walk();
    match node.kind() {
        "decorated_definition" => {
            for child in node.named_children(&mut cursor) {
                if child.kind() == "decorator" {
                    all_refs(ctx, child, out);
                } else {
                    eager_refs(ctx, child, out);
                }
            }
        }
        "function_definition" => {
            if let Some(params) = node.child_by_field_name("parameters") {
                let mut c2 = params.walk();
                for p in params.named_children(&mut c2) {
                    if let Some(v) = p.child_by_field_name("value") {
                        eager_refs(ctx, v, out);
                    }
                    if !ctx.future_annotations {
                        if let Some(t) = p.child_by_field_name("type") {
                            eager_refs(ctx, t, out);
                        }
                    }
                }
            }
            if !ctx.future_annotations {
                if let Some(t) = node.child_by_field_name("return_type") {
                    eager_refs(ctx, t, out);
                }
            }
        }
        "class_definition" => {
            if let Some(bases) = node.child_by_field_name("superclasses") {
                eager_refs(ctx, bases, out);
            }
            if let Some(body) = node.child_by_field_name("body") {
                for stmt in body.named_children(&mut cursor) {
                    eager_refs(ctx, stmt, out);
                }
            }
        }
        "lambda" => {}
        "assignment" if ctx.future_annotations => {
            for field in ["left", "right"] {
                if let Some(c) = node.child_by_field_name(field) {
                    eager_refs(ctx, c, out);
                }
            }
        }
        "identifier" => add_ref(ctx, node, out),
        "import_statement" | "import_from_statement" => {}
        _ => {
            for child in node.named_children(&mut cursor) {
                eager_refs(ctx, child, out);
            }
        }
    }
}

fn add_ref(ctx: &Ctx, node: Node, out: &mut HashSet<String>) {
    if is_reference(node) {
        if let Ok(t) = node.utf8_text(ctx.src.as_bytes()) {
            out.insert(t.to_string());
        }
    }
}

/// False for identifiers that bind or label a name rather than read one.
fn is_reference(node: Node) -> bool {
    let Some(parent) = node.parent() else { return true };
    let is_field = |field: &str| parent.child_by_field_name(field).is_some_and(|c| c.id() == node.id());
    match parent.kind() {
        "attribute" => !is_field("attribute"),
        "keyword_argument" => !is_field("name"),
        "function_definition" | "class_definition" => !is_field("name"),
        "default_parameter" | "typed_default_parameter" => !is_field("name"),
        "parameters" | "lambda_parameters" | "typed_parameter" | "list_splat_pattern"
        | "dictionary_splat_pattern" | "type_parameter" => false,
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// Text handling

fn parse(src: &str) -> Result<tree_sitter::Tree, Error> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .map_err(|e| Error(format!("loading Python grammar: {e}")))?;
    let tree = parser.parse(src, None).ok_or_else(|| Error("parser failed".into()))?;
    if tree.root_node().has_error() {
        let line = first_error(tree.root_node()).map_or(0, |n| n.start_position().row + 1);
        return Err(Error(format!("syntax error near line {line}; file left unchanged")));
    }
    Ok(tree)
}

fn first_error(node: Node) -> Option<Node> {
    if node.is_error() || node.is_missing() {
        return Some(node);
    }
    let mut cursor = node.walk();
    let children: Vec<Node> = node.children(&mut cursor).collect();
    children.into_iter().filter(|c| c.has_error()).find_map(first_error)
}

/// Lines including their terminators.
fn split_lines(src: &str) -> Vec<&str> {
    src.split_inclusive('\n').collect()
}

fn apply_replacements(src: &str, lines: &[&str], reps: &[(usize, usize, String)]) -> String {
    let mut out = String::with_capacity(src.len() + 64);
    let mut line = 0;
    for (start, end, text) in reps {
        for l in &lines[line..*start] {
            out.push_str(l);
        }
        out.push_str(text);
        line = end + 1;
    }
    for l in &lines[line.min(lines.len())..] {
        out.push_str(l);
    }
    if !src.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

/// The output must parse, contain the same non-blank lines, and keep every
/// statement other than a definition unchanged and in the same order.
fn verify(before: &str, after: &str) -> Result<(), Error> {
    let tree = parse(after).map_err(|e| Error(format!("internal error, output does not parse: {e}")))?;
    let before_tree = parse(before)?;
    let fixed = |root: Node, src: &str| -> Vec<String> {
        let mut cursor = root.walk();
        let v = root
            .named_children(&mut cursor)
            .filter(|c| !is_definition(*c) && c.kind() != "comment")
            .map(|c| c.utf8_text(src.as_bytes()).unwrap_or("").to_string())
            .collect();
        v
    };
    if fixed(before_tree.root_node(), before) != fixed(tree.root_node(), after) {
        return Err(Error("internal error, non-definition statements moved".into()));
    }
    let norm = |s: &str| {
        let mut v: Vec<&str> =
            s.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
        v.sort_unstable();
        v.into_iter().map(str::to_string).collect::<Vec<_>>()
    };
    if norm(before) != norm(after) {
        return Err(Error("internal error, output lines differ from input".into()));
    }
    Ok(())
}
