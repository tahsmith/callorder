use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
usage: pyramid [--check | --stdout] PATH...

Reorder top-level Python definitions: public names first, then callers above
callees, so the most deeply nested helpers come last.

PATH is a .py file, a directory (searched recursively), or - for stdin.
Files are rewritten in place unless an option is given.

  --check    report files that would change; exit 1 if any would
  --stdout   print the result instead of writing it (one file only)
";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Write,
    Check,
    Stdout,
}

fn main() -> ExitCode {
    let mut mode = Mode::Write;
    let mut paths = Vec::new();
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--check" => mode = Mode::Check,
            "--stdout" => mode = Mode::Stdout,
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
        return match pyramid::reorder(&src) {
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

    let mut failed = false;
    let mut would_change = false;
    for file in &files {
        let src = match std::fs::read_to_string(file) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{}: {e}", file.display());
                failed = true;
                continue;
            }
        };
        let out = match pyramid::reorder(&src) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("{}: {e}", file.display());
                failed = true;
                continue;
            }
        };
        for w in &out.warnings {
            eprintln!("{}: {w}", file.display());
        }
        match mode {
            Mode::Stdout => {
                let _ = std::io::stdout().write_all(out.text.as_bytes());
            }
            Mode::Check => {
                if out.changed {
                    println!("would reorder {}", file.display());
                    would_change = true;
                }
            }
            Mode::Write => {
                if out.changed {
                    if let Err(e) = std::fs::write(file, &out.text) {
                        eprintln!("{}: {e}", file.display());
                        failed = true;
                    } else {
                        println!("reordered {}", file.display());
                    }
                }
            }
        }
    }

    if failed {
        ExitCode::from(2)
    } else if would_change {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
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
