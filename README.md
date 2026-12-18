# pyramid

Reorders the top-level functions and classes of Python 3.12+ files into a
pyramid: public definitions first, then the rest in call-graph order, so each
definition sits above the definitions it uses and the most deeply nested
helpers come last.

```
cargo build --release
target/release/pyramid [--check | --stdout] [--verify] PATH...
```

`PATH` is a `.py` file, a directory (searched recursively; hidden directories,
`__pycache__`, `venv`, `node_modules` and `target` are skipped), or `-` for
stdin to stdout. Files are rewritten in place by default.

- `--check`: list files that would change; exit 1 if any would.
- `--stdout`: print the result for one file instead of writing it.
- `--verify`: also re-parse each changed file and compare its other
  statements with the input (about twice as slow; see Safety).

Exit status 2 means a file could not be read or parsed. Parsing uses Ruff's
Python parser (`ruff_python_parser`); files are processed in parallel.

## Ordering

Within each run of consecutive top-level `def`/`class` statements:

1. Public definitions come first. Public means listed in a literal `__all__`
   if the module has one, otherwise a name without a leading underscore
   (dunder names are public).
2. Definitions are ordered by depth: the longest chain of references from a
   definition that nothing in the run references. A caller always has a
   smaller depth than what it calls, so callers come first and the deepest
   helpers come last. Mutually recursive definitions share a depth.
3. Ties follow reading order: reading the definitions already placed from
   the top, the one referenced first comes first. Definitions not referenced
   by anything above keep their original order.

## What does not move

- Any other top-level statement (imports, assignments, `type` aliases,
  `if __name__ == "__main__":`, `try` blocks). These split the definitions
  into separate runs, and no definition crosses one, so module-level code sees
  the same names at the same point.
- References Python evaluates when the definition executes: decorators, base
  classes, metaclasses, default values, class-body statements, and
  annotations (unless the module has `from __future__ import annotations`).
  Code run then can call further functions (a metaclass's `__new__`, a
  decorator's body), so the referenced definition and everything it
  references in turn stay above the user, even if that breaks rule 1 or 2.

Comments directly above a definition move with it. Consecutive definitions
with the same name (`@overload` stubs and implementation) move as one block.
A run that defines the same name twice non-consecutively is left unchanged.
Between moved definitions, the run's most common number of blank lines is used.

- Definitions that run code when they execute keep their original relative
  order: classes with bases or a metaclass, definitions with a decorator not
  on a short list of standard inert ones (`overload`, `property`,
  `staticmethod`, `classmethod`, `cache`, `lru_cache`, `dataclass`,
  `contextmanager`, `abstractmethod`, `fixture`, ...), and definitions that
  call something when they execute. Such code can register the definition
  (Django models, URL routes), so the order can be observable. A decorator
  not on the list may also call the function it decorates, so that
  function's callees stay above it.

## Safety

Every moved definition must occupy whole lines (it starts at column 0 and
only a comment may follow it on its last line), each reordered run must lie
strictly between its neighbouring statements, and each replaced region must
keep the same non-blank lines. Together these guarantee that the output
parses and that every other statement is unchanged; a run that fails a check
is left unchanged with a warning. `--verify` additionally re-parses the
output and compares every non-definition statement. Running the tool twice
gives the same result as once.

The order of names in the module's namespace changes, which code that
iterates over a module's attributes in definition order can observe.

## Limitations

- Name references are found syntactically. A local variable read in a
  function body that shares a name with a top-level definition counts as a
  reference.
- Definition-time constraints are an over-approximation: everything reachable
  from a definition-time reference is assumed to run at definition time. When
  this produces a cycle, the run is left unchanged with a warning.

## Tests on large packages

`corpus/run_corpus.py` runs the tool over pinned releases of Django and PyTorch
(CPU wheel) and compares each original tree with its reordered copy:

- a second run of the tool changes nothing;
- the same files compile;
- importing every module gives the same failures;
- Django's own test suite gives the same failures; a PyTorch smoke test
  (training, DataLoader, fx, `torch.func`, `torch.compile`, `torch.export`,
  gradcheck) gives identical results.

```
cargo build --release
python3 corpus/run_corpus.py [django] [torch]
```

It needs `uv`, network access and about 4 GB of disk under `target/corpus`.
The results of the original Django test suite are cached after the first run.

## Performance

On a 2-core machine (`--check`, warm file cache):

| Corpus | Files | Size | Time |
|---|---|---|---|
| Django 6.1.4 (package and tests) | 2,923 | 19 MB | 0.34 s |
| PyTorch 2.16.0 (`torch/`) | 2,512 | 55 MB | 0.84 s |

Files are processed in parallel. Parsing takes about three quarters of the
time. `cargo run --release --example bench -- DIR` reports single-threaded
parse and reorder times.

Set `PYRAMID_DEBUG=1` to print each run's items, sort keys, references and
ordering constraints to stderr.
