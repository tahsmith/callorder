# callorder

[![CI](https://github.com/tahsmith/callorder/actions/workflows/ci.yml/badge.svg)](https://github.com/tahsmith/callorder/actions/workflows/ci.yml)

Reorders the top-level functions and classes of Python 3.12+ files so that a
module reads from the top down: public definitions first, each definition
above the definitions it uses, and the most deeply nested helpers last. This
puts the most important code first, which makes modules easier for people and
coding agents to read (see [Why](#why)).

It changes only the order of definitions, not their text, and it keeps every
ordering that Python can observe when the module runs (see
[What does not move](#what-does-not-move)).

## Why

A module in this order is structured like a news article written as an
inverted pyramid: the most important information comes first, and each part
below adds detail to what is above it. The public interface is at the top,
then the helpers it calls, then the helpers those call.

This makes a module easier to read for both people and coding agents:

- **Reading from the top gives the most useful part first.** The first screen,
  or the first slice of lines an agent reads, shows what the module provides
  and how it is composed. A reader can stop once they have enough detail.
- **Each name is explained below where it is used.** When a reader reaches a
  call to `_helper`, its definition is further down, in the direction they are
  already reading, not somewhere above that they have passed.
- **Agents read files in slices.** A coding agent typically opens a file at
  the top, reads a range of lines, and uses grep to find a name and read the
  lines around it. With callers above callees, a match on a definition is
  followed by the code it depends on, so the next slice down continues it
  instead of jumping back up the file.
- **The order is consistent across a codebase.** A reader who knows the rule
  knows where to look for a definition without searching.

## Example

Before:

```python
import json


def _read(path):
    with open(path) as f:
        return f.read()


def _parse(text):
    return json.loads(text)


def _check(config):
    if "name" not in config:
        raise ValueError("config has no name")
    return config


def load_config(path):
    return _check(_parse(_read(path)))


def main():
    print(load_config("config.json"))
```

After `callorder example.py`:

```python
import json


def main():
    print(load_config("config.json"))


def load_config(path):
    return _check(_parse(_read(path)))


def _check(config):
    if "name" not in config:
        raise ValueError("config has no name")
    return config


def _parse(text):
    return json.loads(text)


def _read(path):
    with open(path) as f:
        return f.read()
```

## Install

With pip, pipx or uv (prebuilt binaries for Linux, macOS and Windows):

```
pip install callorder
pipx install callorder
uv tool install callorder
```

Or with Cargo:

```
cargo install --git https://github.com/tahsmith/callorder
```

### pre-commit

```yaml
repos:
  - repo: https://github.com/tahsmith/callorder
    rev: v0.1.0
    hooks:
      - id: callorder          # reorder files
      # - id: callorder-check  # or only report files that would change
```

pre-commit compiles the hook from source on first use, installing Rust if
needed; this takes a minute or two. To use an installed `callorder` instead:

```yaml
repos:
  - repo: local
    hooks:
      - id: callorder
        name: callorder
        entry: callorder
        language: system
        types: [python]
```

## Usage

```
callorder [--check | --stdout | --strict] [--verify] PATH...
```

`PATH` is a `.py` file, a directory (searched recursively; hidden
directories, `__pycache__`, `venv`, `node_modules` and `target` are skipped),
or `-` to read stdin and write stdout. Files are rewritten in place by
default.

| Option | Effect |
|---|---|
| `--check` | List files that would change; exit 1 if any would. |
| `--stdout` | Print the result for one file instead of writing it. |
| `--strict` | Report every pair of definitions that breaks the ordering rules, including those the normal mode leaves in place; change nothing; exit 1 if any. See [Strict mode](#strict-mode). |
| `--verify` | Also re-parse each changed file and compare its other statements with the input. About twice as slow. |

Exit status 2 means a file could not be read or parsed; such files are left
unchanged. Running the tool twice gives the same result as running it once.

## Ordering

Within each run of consecutive top-level `def` and `class` statements:

1. **Public first.** Public means listed in a literal `__all__` if the module
   has one, otherwise a name without a leading underscore (dunder names are
   public).
2. **Callers above callees.** Definitions are ordered by depth: the longest
   chain of references from a definition that nothing in the run references.
   A caller always has a smaller depth than what it calls, so the deepest
   helpers come last. Mutually recursive definitions share a depth.
3. **Reading order for ties.** Reading the definitions already placed from the
   top, the one referenced first comes first. Definitions that nothing above
   references keep their original order.

Comments directly above a definition move with it. Consecutive definitions
with the same name (`@overload` stubs and their implementation) move as one
block. Between moved definitions, the run's most common number of blank lines
is used.

## What does not move

Python executes a module from top to bottom, and some code runs when a
definition executes, not when it is called. The tool keeps everything that
this order can affect:

- **Other statements.** Imports, assignments, `type` aliases,
  `if __name__ == "__main__":` and every other statement that is not a
  definition stay in place. They split the definitions into separate runs,
  and no definition crosses one.
- **Definition-time references.** Decorators, base classes, metaclasses,
  default values, class-body statements and annotations (unless the module
  has `from __future__ import annotations`) are evaluated when the definition
  executes. The definitions they reference, and everything those reference in
  turn, stay above.
- **Definitions with side effects.** Classes with bases or a metaclass,
  definitions with a decorator not known to be inert, and definitions that
  call something when they execute keep their original relative order. Such
  code can register the definition (Django models, URL routes), so the order
  can be observable.
- **Decorators that call the function.** A decorator not known to be inert
  may call the function it decorates, so that function's callees stay above
  it. The inert decorators are `overload`, `override`, `final`, `property`,
  `cached_property`, `setter`, `getter`, `deleter`, `staticmethod`,
  `classmethod`, `abstractmethod`, `cache`, `lru_cache`, `wraps`,
  `dataclass`, `total_ordering`, `contextmanager`, `asynccontextmanager`,
  `runtime_checkable`, `fixture`, `no_type_check` and `deprecated`.

When these constraints conflict, the run is left unchanged and a warning is
printed. A definition that must stay above another is placed directly above
it where possible, rather than above unrelated definitions.

One effect cannot be avoided: the order of names in the module's namespace
changes, which code that iterates over a module's attributes in definition
order can observe.

## Strict mode

`--strict` reports every pair of top-level definitions that breaks the
ordering rules, whether or not the normal mode can fix it, and says why the
normal mode leaves it in place. It changes nothing and exits 1 if it reports
anything. It considers the whole module, across the statements that separate
runs of definitions.

Two kinds of violation are reported:

- a definition below one it uses (except within mutual recursion, and except
  a private definition that uses a public one);
- a public definition below a private one (the first private definition
  above it).

```python
class _Base:
    pass


class Plugin(_Base):
    pass


def _read(path):
    with open(path) as f:
        return f.read()


LIMIT = 3


def load(path):
    return _read(path)[:LIMIT]
```

```
$ callorder --strict example.py
example.py:5: public `Plugin` is below private `_Base` (line 1); not moved: `_Base` is used when `Plugin` is defined
example.py:5: `Plugin` uses `_Base`, which is above it (line 1); not moved: `_Base` is used when `Plugin` is defined
example.py:17: public `load` is below private `_Base` (line 1); not moved past the statement at line 14
example.py:17: `load` uses `_read`, which is above it (line 9); not moved past the statement at line 14
```

The reasons are:

| Reason | Meaning |
|---|---|
| fixed by the normal mode | Running `callorder` fixes it. |
| not moved past the statement at line N | A statement that is not a definition lies between them. |
| not moved: `X` is used when `Y` is defined | Directly or through other definitions; moving it would raise `NameError` or change behaviour. |
| not moved: both run code when defined | Both have side effects at definition time, so their order may be observable. |
| not moved: circular definition-time references, ... | The normal mode leaves the whole run unchanged. |
| not moved: constraints on other definitions place them so | The order is forced by constraints between other definitions. |

## Safety checks

Every moved definition must occupy whole lines (it starts at column 0 and
only a comment may follow it on its last line), each reordered run must lie
strictly between its neighbouring statements, and each replaced region must
keep the same non-blank lines. Together these guarantee that the output
parses and that every other statement is unchanged. A run that fails a check
is left unchanged. `--verify` additionally re-parses the output and compares
every non-definition statement with the input.

## Tested on Django and PyTorch

`corpus/run_corpus.py` reorders pinned releases of Django and PyTorch and
compares each reordered tree with the original:

| Check | Django 6.1.4 | PyTorch 2.16.0 (CPU) |
|---|---|---|
| Files reordered | 260 of 2,923 | 1,208 of 2,512 |
| A second run changes nothing | yes | yes |
| Same files compile | 2,922 files | 2,512 files |
| Importing every module gives the same results | 908 modules | 2,510 modules |
| Behaviour | Django's test suite: 19,749 tests, same results | Smoke test (training, DataLoader, fx, `torch.func`, `torch.compile`, `torch.export`, gradcheck, distributions, linalg): identical results |

```
cargo build --release
python3 corpus/run_corpus.py [django] [torch]
```

It needs [uv](https://docs.astral.sh/uv/), network access and about 4 GB of
disk under `target/corpus`. A full run takes about 20 minutes, most of it
Django's test suite; the results for the original Django tree are cached.

## Performance

On a 2-core machine, `--check`, warm file cache:

| Corpus | Files | Size | Time |
|---|---|---|---|
| Django 6.1.4 (package and tests) | 2,923 | 19 MB | 0.34 s |
| PyTorch 2.16.0 (`torch/`) | 2,512 | 55 MB | 0.84 s |

Files are parsed with Ruff's Python parser (`ruff_python_parser`) and
processed in parallel. Parsing takes about three quarters of the time.

## Limitations

- References are found by name. A local variable read in a function body that
  has the same name as a top-level definition counts as a reference. This can
  make the order less tidy; it cannot make it wrong.
- Definition-time constraints over-approximate: everything reachable from a
  definition-time reference is assumed to run at definition time. Some runs
  that could be reordered safely are left unchanged.
- Only top-level definitions are reordered, not methods within a class.

## Development

```
cargo test
cargo run --release --example bench -- DIR  # single-threaded parse and reorder times
CALLORDER_DEBUG=1 callorder --check FILE    # each run's sort keys, references and constraints
```

## License

MIT
