# pyramid

Reorders the top-level functions and classes of Python 3.12+ files into a
pyramid: public definitions first, then the rest in call-graph order, so each
definition sits above the definitions it uses and the most deeply nested
helpers come last.

```
cargo build --release
target/release/pyramid [--check | --stdout] PATH...
```

`PATH` is a `.py` file, a directory (searched recursively; hidden directories,
`__pycache__`, `venv`, `node_modules` and `target` are skipped), or `-` for
stdin to stdout. Files are rewritten in place by default.

- `--check`: list files that would change; exit 1 if any would.
- `--stdout`: print the result for one file instead of writing it.

Exit status 2 means a file could not be read or parsed.

## Ordering

Within each run of consecutive top-level `def`/`class` statements:

1. Public definitions come first. Public means listed in a literal `__all__`
   if the module has one, otherwise a name without a leading underscore
   (dunder names are public).
2. Definitions are ordered by depth: the longest chain of references from a
   definition that nothing in the run references. A caller always has a
   smaller depth than what it calls, so callers come first and the deepest
   helpers come last. Mutually recursive definitions share a depth.
3. Ties keep their original order.

## What does not move

- Any other top-level statement (imports, assignments, `type` aliases,
  `if __name__ == "__main__":`, `try` blocks). These split the definitions
  into separate runs, and no definition crosses one, so module-level code sees
  the same names at the same point.
- References Python evaluates when the definition executes: decorators, base
  classes, default values, class-body statements, and annotations (unless the
  module has `from __future__ import annotations`). The referenced definition
  stays above its user even if that breaks rule 1 or 2.

Comments directly above a definition move with it. Consecutive definitions
with the same name (`@overload` stubs and implementation) move as one block.
A run that defines the same name twice non-consecutively is left unchanged.
Between moved definitions, the run's most common number of blank lines is used.

## Safety

The output is re-parsed and must contain the same lines, with every
non-definition statement unchanged and in the same order; otherwise the file
is left unchanged. Running the tool twice gives the same result as once.

## Limitations

- Name references are found syntactically. A local variable or attribute that
  shares a name with a top-level definition counts as a reference.
- Parsing uses tree-sitter-python 0.25, which does not accept star
  expressions in subscripts (`x[..., *idx]`). Such files are reported as
  syntax errors and left unchanged.

Set `PYRAMID_DEBUG=1` to print each run's items, sort keys, references and
ordering constraints to stderr.
