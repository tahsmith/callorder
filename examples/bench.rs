//! Single-threaded throughput of parsing alone and of the full reorder.
//! Usage: cargo run --release --example bench -- DIR
use std::time::Instant;

fn main() {
    let dir = std::env::args().nth(1).expect("DIR");
    let mut files = Vec::new();
    let mut stack = vec![std::path::PathBuf::from(dir)];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "py") {
                files.push((p.display().to_string(), std::fs::read_to_string(&p).unwrap_or_default()));
            }
        }
    }
    let bytes: usize = files.iter().map(|(_, f)| f.len()).sum();
    let mut per_file = Vec::new();
    for (name, f) in &files {
        let t0 = Instant::now();
        let _ = ruff_python_parser::parse_module(f);
        let p = t0.elapsed().as_secs_f64();
        let t0 = Instant::now();
        let _ = callorder::reorder(f);
        per_file.push((t0.elapsed().as_secs_f64() - p, name.clone()));
    }
    per_file.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (t, name) in per_file.iter().take(6) {
        println!("  analysis {:.0} ms  {name}", t * 1000.0);
    }
    let t = Instant::now();
    for (_, f) in &files {
        let _ = ruff_python_parser::parse_module(f);
    }
    let parse = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let mut changed = 0;
    for (_, f) in &files {
        if callorder::reorder(f).is_ok_and(|o| o.changed) {
            changed += 1;
        }
    }
    let full = t.elapsed().as_secs_f64();
    let t = Instant::now();
    for (_, f) in &files {
        let _ = callorder::reorder_with(f, true);
    }
    let unchecked = t.elapsed().as_secs_f64();
    println!(
        "{} files, {:.1} MB: parse {parse:.2}s, reorder {full:.2}s, with --verify {unchecked:.2}s ({changed} changed)",
        files.len(),
        bytes as f64 / 1e6
    );
}
