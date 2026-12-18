use pyramid::reorder;

fn run(src: &str) -> String {
    reorder(src).expect("reorder failed").text
}

/// Top-level definition names in file order.
fn names(src: &str) -> Vec<String> {
    src.lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("def ").or_else(|| l.strip_prefix("class "))?;
            Some(rest.split(|c: char| !c.is_alphanumeric() && c != '_').next()?.to_string())
        })
        .collect()
}

#[test]
fn public_first_then_callers_above_callees() {
    let src = "\
import os


def _leaf():
    return 1


def _mid():
    return _leaf()


def api():
    return _mid() + _other()


def _other():
    return _leaf()
";
    assert_eq!(names(&run(src)), ["api", "_mid", "_other", "_leaf"]);
}

#[test]
fn deepest_helper_is_last() {
    let src = "\
def _c():
    pass


def _b():
    _c()


def _a():
    _b()
    _c()


def main():
    _a()
    _c()
";
    assert_eq!(names(&run(src)), ["main", "_a", "_b", "_c"]);
}

#[test]
fn already_ordered_is_unchanged() {
    let src = "\
def main():
    helper()


def helper():
    pass
";
    let out = reorder(src).unwrap();
    assert!(!out.changed);
    assert_eq!(out.text, src);
}

#[test]
fn base_class_stays_above_subclass() {
    let src = "\
class _Base:
    pass


class Public(_Base):
    pass
";
    assert_eq!(names(&run(src)), ["_Base", "Public"]);
}

#[test]
fn decorator_and_default_are_definition_time() {
    let src = "\
def _deco(f):
    return f


def _limit():
    return 3


@_deco
def api(x=_limit()):
    return x
";
    assert_eq!(names(&run(src)), ["_deco", "_limit", "api"]);
}

#[test]
fn annotations_are_lazy_with_future_import() {
    let eager = "\
class _T:
    pass


def api(x: _T) -> None:
    pass
";
    // Without the future import the annotation is evaluated at definition
    // time, so `_T` must stay above `api`.
    assert_eq!(names(&run(eager)), ["_T", "api"]);

    let lazy = "\
from __future__ import annotations


class _T:
    pass


def api(x: _T) -> None:
    pass
";
    assert_eq!(names(&run(lazy)), ["api", "_T"]);
}

#[test]
fn comments_move_with_their_definition() {
    let src = "\
# helper comment
def _helper():
    pass


# api comment
def api():
    _helper()
";
    let out = run(src);
    assert_eq!(
        out,
        "\
# api comment
def api():
    _helper()


# helper comment
def _helper():
    pass
"
    );
}

#[test]
fn barrier_statements_stay_in_place() {
    let src = "\
def _a():
    pass


def b():
    _a()


X = b()


def _c():
    pass


def d():
    _c()


if __name__ == \"__main__\":
    d()
";
    let out = run(src);
    assert_eq!(names(&out), ["b", "_a", "d", "_c"]);
    assert!(out.find("X = b()").unwrap() < out.find("def d").unwrap());
    assert!(out.trim_end().ends_with("d()"));
}

#[test]
fn overloads_stay_together() {
    let src = "\
from typing import overload


def _impl(x):
    return x


@overload
def f(x: int) -> int: ...
@overload
def f(x: str) -> str: ...
def f(x):
    return _impl(x)
";
    let out = run(src);
    let f = out.find("@overload").unwrap();
    let imp = out.find("def _impl").unwrap();
    assert!(f < imp);
    assert!(out.contains("def f(x: int) -> int: ...\n@overload\ndef f(x: str) -> str: ...\ndef f(x):"));
}

#[test]
fn dunder_all_defines_public() {
    let src = "\
__all__ = [\"run\"]


def helper():
    pass


def run():
    helper()
";
    assert_eq!(names(&run(src)), ["run", "helper"]);
}

#[test]
fn mutual_recursion_keeps_original_order() {
    let src = "\
def _odd(n):
    return n != 0 and _even(n - 1)


def _even(n):
    return n == 0 or _odd(n - 1)


def is_even(n):
    return _even(n)
";
    assert_eq!(names(&run(src)), ["is_even", "_odd", "_even"]);
}

#[test]
fn python_312_syntax() {
    let src = "\
type Pair[T] = tuple[T, T]


def _swap[T](p: Pair[T]) -> Pair[T]:
    return (p[1], p[0])


def api[T](p: Pair[T]) -> Pair[T]:
    match p:
        case (a, b):
            return _swap((a, b))
    return p
";
    assert_eq!(names(&run(src)), ["api", "_swap"]);
}

#[test]
fn syntax_error_is_reported() {
    assert!(reorder("def f(:\n    pass\n").is_err());
}

#[test]
fn trailing_comment_does_not_join_the_next_definition() {
    let src = "\
X = 1  # trailing comment


def _helper():
    pass


def api():
    _helper()
";
    let out = run(src);
    assert!(out.starts_with("X = 1  # trailing comment\n"));
    assert_eq!(names(&out), ["api", "_helper"]);
}
