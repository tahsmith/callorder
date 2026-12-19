use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

// The parser allocates many small nodes; mimalloc is markedly faster for that.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE: &str = "\
usage: callorder [--check | --stdout | --strict] [--verify] PATH...

Reorder top-level Python definitions: public names first, then callers above
callees, so the most deeply nested helpers come last.

PATH is a .py file, a directory (searched recursively), or - for stdin.
Files are rewritten in place unless an option is given.

  --check    report files that would change; exit 1 if any would
  --stdout   print the result instead of writing it (one file only)
  --strict   report every definition that is out of order, including
             those the normal mode leaves in place because moving them
             might change behaviour; change nothing; exit 1 if any
  --verify   also re-parse each changed file and compare its other statements
  --version  print the version
";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Write,
    Check,
    Stdout,
    Strict,
}

fn main() -> ExitCode {
    let mut mode = Mode::Write;
    let mut full_check = false;
    let mut paths = Vec::new();
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--check" => mode = Mode::Check,
            "--stdout" => mode = Mode::Stdout,
            "--strict" => mode = Mode::Strict,
            "--verify" => full_check = true,
            "--version" => {
                println!("callorder {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            a if a.starts_with("--") => {
                eprint!("unknown option {a}\n{USAGE}");
                return ExitCode::from(2);
            }
            _ => paths.push(arg),
        }
    }
    if paths.is_empty() {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }

    if paths == ["-"] {
        let mut src = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut src) {
            eprintln!("stdin: {e}");
            return ExitCode::from(2);
        }
        if mode == Mode::Strict {
            let r = strict_report("stdin", &src);
            let _ = std::io::stdout().write_all(r.stdout.as_bytes());
            let _ = std::io::stderr().write_all(r.stderr.as_bytes());
            return if r.failed { ExitCode::from(2) } else if r.changed { ExitCode::from(1) } else { ExitCode::SUCCESS };
        }
        return match callorder::reorder_with(&src, full_check) {
            Ok(out) => {
                for w in &out.warnings {
                    eprintln!("stdin: {w}");
                }
                if mode == Mode::Check {
                    return if out.changed { ExitCode::from(1) } else { ExitCode::SUCCESS };
                }
                let _ = std::io::stdout().write_all(out.text.as_bytes());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("stdin: {e}");
                ExitCode::from(2)
            }
        };
    }

    let mut files = Vec::new();
    for p in &paths {
        collect_files(Path::new(p), &mut files);
    }
    if mode == Mode::Stdout && files.len() != 1 {
        eprintln!("--stdout takes exactly one file");
        return ExitCode::from(2);
    }

    let reports = run_parallel(&files, mode, full_check);
    let mut failed = false;
    let mut would_change = false;
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
    for r in &reports {
        let _ = out.write_all(r.stdout.as_bytes());
        let _ = err.write_all(r.stderr.as_bytes());
        failed |= r.failed;
        would_change |= r.changed && matches!(mode, Mode::Check | Mode::Strict);
    }

    if failed {
        ExitCode::from(2)
    } else if would_change {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

#[derive(Default)]
struct Report {
    stdout: String,
    stderr: String,
    failed: bool,
    changed: bool,
}

/// Process files on all cores; reports come back in file order.
fn run_parallel(files: &[PathBuf], mode: Mode, full_check: bool) -> Vec<Report> {
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(files.len().max(1));
    let mut reports: Vec<(usize, Report)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(file) = files.get(i) else { break };
                        done.push((i, process(file, mode, full_check)));
                    }
                    done
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    reports.sort_unstable_by_key(|(i, _)| *i);
    reports.into_iter().map(|(_, r)| r).collect()
}

fn process(file: &Path, mode: Mode, full_check: bool) -> Report {
    let mut r = Report::default();
    let name = file.display();
    let src = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) => {
            r.stderr = format!("{name}: {e}\n");
            r.failed = true;
            return r;
        }
    };
    if mode == Mode::Strict {
        return strict_report(&name.to_string(), &src);
    }
    let out = match callorder::reorder_with(&src, full_check) {
        Ok(o) => o,
        Err(e) => {
            r.stderr = format!("{name}: {e}\n");
            r.failed = true;
            return r;
        }
    };
    for w in &out.warnings {
        r.stderr.push_str(&format!("{name}: {w}\n"));
    }
    r.changed = out.changed;
    match mode {
        Mode::Stdout => r.stdout = out.text,
        Mode::Check if out.changed => r.stdout = format!("would reorder {name}\n"),
        Mode::Write if out.changed => match std::fs::write(file, &out.text) {
            Ok(()) => r.stdout = format!("reordered {name}\n"),
            Err(e) => {
                r.stderr.push_str(&format!("{name}: {e}\n"));
                r.failed = true;
            }
        },
        _ => {}
    }
    r
}

/// One `path:line: message` line per violation; `changed` means any.
fn strict_report(name: &str, src: &str) -> Report {
    let mut r = Report::default();
    match callorder::violations(src) {
        Ok(vs) => {
            for v in &vs {
                r.stdout.push_str(&format!("{name}:{}: {v}\n", v.line));
            }
            r.changed = !vs.is_empty();
        }
        Err(e) => {
            r.stderr = format!("{name}: {e}\n");
            r.failed = true;
        }
    }
    r
}

fn collect_files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        out.push(path.to_path_buf());
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        eprintln!("{}: cannot read", path.display());
        return;
    };
    let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.is_dir() {
            let skip = name.starts_with('.')
                || matches!(name, "__pycache__" | "node_modules" | "venv" | "target");
            if !skip {
                collect_files(&p, out);
            }
        } else if name.ends_with(".py") {
            out.push(p);
        }
    }
}
