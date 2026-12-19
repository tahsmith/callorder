#!/usr/bin/env python3
"""Run callorder over large real packages and check that behaviour is unchanged.

For each package the original tree and a reordered copy are compared:

1. callorder runs over every .py file; a second run must change nothing.
2. The same files must compile (the original may contain deliberate errors).
3. Importing every module must give the same failures.
4. Package behaviour: Django's own test suite must give the same failures;
   a PyTorch smoke test (training, fx, torch.func, torch.compile, export)
   must give identical results.

Usage: python3 corpus/run_corpus.py [django] [torch] [--work DIR]
Needs uv and network access. Build callorder first (cargo build --release).
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CALLORDER = ROOT / "target" / "release" / "callorder"
PYTHON = "3.12"

DJANGO_TAG = "6.1.4"
DJANGO_TEST_DEPS = [
    "asgiref", "sqlparse", "tblib", "jinja2", "pyyaml", "pillow", "argon2-cffi",
    "bcrypt", "docutils", "numpy", "tzdata",
]
TORCH = "torch==2.16.0+cpu"
TORCH_INDEX = "https://download.pytorch.org/whl/cpu"

# Imports every module under a package directory in sorted order, one process.
IMPORT_ALL = r"""
import importlib, json, os, sys
root, pkg = sys.argv[1], sys.argv[2]
sys.path.insert(0, root)
mods = []
for dirpath, dirnames, files in os.walk(os.path.join(root, pkg)):
    dirnames[:] = sorted(d for d in dirnames if d != "__pycache__")
    if "__init__.py" not in files:
        dirnames[:] = []
        continue
    rel = os.path.relpath(dirpath, root).replace(os.sep, ".")
    for f in sorted(files):
        if f.endswith(".py") and f != "__main__.py":
            mods.append(rel if f == "__init__.py" else rel + "." + f[:-3])
failed = {}
for m in mods:
    try:
        importlib.import_module(m)
    except BaseException as e:
        failed[m] = type(e).__name__
print(json.dumps({"modules": len(mods), "failed": failed}))
"""

# Compiles every .py file under a directory; prints the ones that fail.
COMPILE_ALL = r"""
import json, os, sys
root = sys.argv[1]
failed, n = [], 0
for dirpath, dirnames, files in os.walk(root):
    dirnames[:] = [d for d in dirnames if not d.startswith(".")]
    for f in files:
        if f.endswith(".py"):
            n += 1
            p = os.path.join(dirpath, f)
            try:
                with open(p, "rb") as fh:
                    compile(fh.read(), p, "exec")
            except BaseException:
                failed.append(os.path.relpath(p, root))
print(json.dumps({"files": n, "failed": sorted(failed)}))
"""

TORCH_SMOKE = r"""
import json, torch
out = {}
def check(name, fn):
    try:
        out[name] = fn()
    except BaseException as e:
        out[name] = "error: " + type(e).__name__

torch.manual_seed(0)
torch.set_num_threads(1)
model = torch.nn.Sequential(torch.nn.Linear(8, 16), torch.nn.ReLU(), torch.nn.Linear(16, 1))
x, y = torch.randn(64, 8), torch.randn(64, 1)

def train():
    opt = torch.optim.AdamW(model.parameters(), lr=1e-2)
    losses = []
    for _ in range(20):
        opt.zero_grad()
        loss = torch.nn.functional.mse_loss(model(x), y)
        loss.backward()
        opt.step()
        losses.append(loss.item())
    return losses

def conv():
    net = torch.nn.Sequential(torch.nn.Conv2d(3, 4, 3), torch.nn.BatchNorm2d(4),
                              torch.nn.AdaptiveAvgPool2d(1), torch.nn.Flatten())
    data = torch.utils.data.TensorDataset(torch.randn(16, 3, 8, 8))
    loader = torch.utils.data.DataLoader(data, batch_size=4)
    return [net(b).sum().item() for (b,) in loader]

def compiled(backend):
    torch._dynamo.reset()
    return round(torch.compile(model, backend=backend)(x).sum().item(), 4)

check("train", train)
check("conv_dataloader", conv)
check("fx", lambda: torch.fx.symbolic_trace(model)(x).sum().item())
check("func_vmap_grad", lambda: torch.func.vmap(torch.func.grad(
    lambda a: (a.sin() * a).sum()))(torch.randn(4, 3)).sum().item())
check("compile_aot_eager", lambda: compiled("aot_eager"))
check("compile_inductor", lambda: compiled("inductor"))
check("export", lambda: torch.export.export(model, (x,)).module()(x).sum().item())
check("gradcheck", lambda: torch.autograd.gradcheck(
    lambda a: (a.sin() * a).sum(), (torch.randn(3, dtype=torch.double, requires_grad=True),)))
check("distributions", lambda: torch.distributions.Normal(0.0, 1.0).log_prob(torch.tensor(0.5)).item())
check("linalg", lambda: torch.linalg.svdvals(torch.arange(9.0).reshape(3, 3)).tolist())
print(json.dumps(out))
"""


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("packages", nargs="*", default=["django", "torch"], choices=["django", "torch"])
    ap.add_argument("--work", type=Path, default=ROOT / "target" / "corpus")
    args = ap.parse_args()

    if not CALLORDER.exists():
        sys.exit(f"{CALLORDER} not found; run cargo build --release")
    args.work.mkdir(parents=True, exist_ok=True)

    results = {}
    for pkg in args.packages:
        results[pkg] = {"django": run_django, "torch": run_torch}[pkg](args.work / pkg)

    print("\n=== summary ===")
    ok = True
    for pkg, checks in results.items():
        for name, (passed, detail) in checks.items():
            ok &= passed
            print(f"{'PASS' if passed else 'FAIL'}  {pkg:7} {name:12} {detail}")
    (args.work / "results.json").write_text(json.dumps(results, indent=2))
    return 0 if ok else 1


def run_django(work: Path) -> dict:
    orig = work / "orig"
    if not orig.exists():
        sh(["git", "clone", "-q", "--depth", "1", "--branch", DJANGO_TAG,
            "https://github.com/django/django.git", orig])
    new = work / "reordered"
    checks = {"callorder": reorder_tree(orig, new)}

    py = make_venv(work / "venv", DJANGO_TEST_DEPS)
    checks["compile"] = compare_compile(py, orig, new)
    checks["import_all"] = compare_json(
        "import failures",
        run_json(py, IMPORT_ALL, orig, "django"),
        run_json(py, IMPORT_ALL, new, "django"),
    )
    checks["test_suite"] = compare_django_tests(py, orig, new)
    return checks


def run_torch(work: Path) -> dict:
    # The reordered venv is installed with copies, not links into uv's cache,
    # and its torch package is replaced by a copy, because callorder rewrites
    # files in place.
    py_orig = make_venv(work / "venv-orig", [TORCH, "numpy"], index=TORCH_INDEX)
    py_new = make_venv(work / "venv-reordered", [TORCH, "numpy"], index=TORCH_INDEX, copy=True)
    site_orig, site_new = site_packages(py_orig), site_packages(py_new)

    # Start from a fresh copy (new files, not links) of the original package.
    checks = {"callorder": reorder_tree(site_orig / "torch", site_new / "torch")}

    checks["compile"] = compare_compile(py_orig, site_orig / "torch", site_new / "torch")
    checks["import_all"] = compare_json(
        "import failures",
        run_json(py_orig, IMPORT_ALL, site_orig, "torch"),
        run_json(py_new, IMPORT_ALL, site_new, "torch"),
    )
    checks["smoke"] = compare_json(
        "smoke results", run_json(py_orig, TORCH_SMOKE), run_json(py_new, TORCH_SMOKE)
    )
    return checks


# ---------------------------------------------------------------------------


def reorder_tree(orig: Path | None, new: Path) -> tuple[bool, str]:
    """Run callorder over `new` (a fresh copy of `orig` if given), then again
    to check that a second pass changes nothing."""
    if orig is not None:
        if new.exists():
            shutil.rmtree(new)
        shutil.copytree(orig, new, symlinks=True, ignore=shutil.ignore_patterns(".git", "__pycache__"))
    t = time.time()
    first = sh([CALLORDER, new], capture=True, check=False)
    elapsed = time.time() - t
    reordered = sum(l.startswith("reordered ") for l in first.stdout.splitlines())
    errors = [l for l in first.stderr.splitlines() if "syntax error" in l]
    warnings = [l for l in first.stderr.splitlines() if "syntax error" not in l]
    for line in first.stderr.splitlines():
        print("  callorder:", line.replace(str(new) + "/", ""))
    second = sh([CALLORDER, "--check", new], capture=True, check=False)
    unstable = [l for l in second.stdout.splitlines() if l.startswith("would reorder")]
    for line in unstable:
        print("  not stable:", line)
    files = sum(1 for _ in new.rglob("*.py"))
    detail = (f"{files} files, {reordered} reordered in {elapsed:.1f}s, "
              f"{len(errors)} unparsed, {len(warnings)} warnings, {len(unstable)} unstable")
    return not unstable and first.returncode in (0, 2), detail


def compare_compile(py: Path, orig: Path, new: Path) -> tuple[bool, str]:
    a, b = run_json(py, COMPILE_ALL, orig), run_json(py, COMPILE_ALL, new)
    if a["failed"] != b["failed"]:
        print("  compile failures differ:", sorted(set(a["failed"]) ^ set(b["failed"])))
        return False, "compile failures differ"
    return True, f"{b['files']} files, same {len(b['failed'])} failures"


def compare_json(what: str, a: dict, b: dict) -> tuple[bool, str]:
    if a != b:
        if "failed" in a and "failed" in b:
            fa, fb = a["failed"], b["failed"]
            for m in sorted(set(fa) | set(fb)):
                if fa.get(m) != fb.get(m):
                    print(f"  {m}: original {fa.get(m, 'ok')}, reordered {fb.get(m, 'ok')}")
        else:
            print(f"  {what} differ:\n    original:  {json.dumps(a)}\n    reordered: {json.dumps(b)}")
        return False, f"{what} differ"
    if "modules" in a:
        return True, f"{a['modules']} modules, same {len(a['failed'])} failures"
    errors = [k for k, v in a.items() if isinstance(v, str) and v.startswith("error")]
    return True, f"identical; {len(a) - len(errors)} ok" + (f", both error in {errors}" if errors else "")


def compare_django_tests(py: Path, orig: Path, new: Path) -> tuple[bool, str]:
    # The original tree never changes, so its results are cached.
    cache = orig.parent / f"tests-orig-{DJANGO_TAG}.json"
    if cache.exists():
        a_list, total_a = json.loads(cache.read_text())
        a = set(a_list)
    else:
        a, total_a = django_test_failures(py, orig)
        cache.write_text(json.dumps([sorted(a), total_a]))
    b, total_b = django_test_failures(py, new)
    if a != b or total_a != total_b:
        print(f"  only original fails: {sorted(a - b)}\n  only reordered fails: {sorted(b - a)}")
        return False, f"results differ ({total_a} vs {total_b} tests)"
    return True, f"{total_b} tests, same {len(b)} failures"


def django_test_failures(py: Path, tree: Path) -> tuple[set[str], int]:
    env = dict(os.environ, PYTHONPATH=str(tree))
    r = sh([py, "-u", "runtests.py", "--parallel", str(os.cpu_count() or 1), "-v", "1"],
           cwd=tree / "tests", env=env, capture=True, check=False, timeout=7200)
    (tree.parent / f"tests-{tree.name}.log").write_text(r.stdout + r.stderr)
    failures = set(re.findall(r"^(?:FAIL|ERROR): (.+)$", r.stderr, re.M))
    ran = re.search(r"^Ran (\d+) tests", r.stderr, re.M)
    return failures, int(ran.group(1)) if ran else -1


def make_venv(path: Path, packages: list[str], index: str | None = None, copy: bool = False) -> Path:
    py = path / "bin" / "python"
    if not py.exists():
        sh(["uv", "venv", "-q", "--managed-python", "--python", PYTHON, path])
        cmd = ["uv", "pip", "install", "-q", "--python", py, *packages]
        if index:
            cmd += ["--extra-index-url", index]
        if copy:
            cmd += ["--link-mode", "copy"]
        sh(cmd)
    return py


def site_packages(py: Path) -> Path:
    return Path(sh([py, "-c", "import sysconfig; print(sysconfig.get_path('purelib'))"],
                   capture=True).stdout.strip())


def run_json(py: Path, script: str, *args) -> dict:
    r = sh([py, "-c", script, *map(str, args)], capture=True, check=False, timeout=3600)
    lines = r.stdout.strip().splitlines()
    if r.returncode != 0 or not lines:
        print(r.stderr[-3000:])
        raise SystemExit(f"helper script failed with exit code {r.returncode}")
    return json.loads(lines[-1])


def sh(cmd, capture=False, check=True, **kw) -> subprocess.CompletedProcess:
    shown = ["<script>" if "\n" in str(c) else str(c) for c in cmd]
    print("+", " ".join(shown), flush=True)
    return subprocess.run(list(map(str, cmd)), check=check, text=True, capture_output=capture, **kw)


if __name__ == "__main__":
    sys.exit(main())
