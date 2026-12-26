//! Runs the self-checking programs `make programs` builds (GCC's C torture and NEON intrinsics
//! tests) on the bare machine. Without them this reports and passes.
//!
//! `SUBIMAGO_TEST=text` runs only programs whose name contains it, and prints their output.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use subimago_machine::{Machine, MachineConfig, Stop, RAM_BASE};

/// Programs that cannot pass here, and why.
const SKIP: &[(&str, &str)] = &[
    ("neon-O0-vdot-exec", "FEAT_DotProd is not implemented (nor announced)"),
    ("neon-O2-vdot-exec", "FEAT_DotProd is not implemented (nor announced)"),
    ("neon-O0-vrecpe", "expects flush-to-zero, which is not implemented"),
    ("neon-O2-vrecpe", "expects flush-to-zero, which is not implemented"),
];

fn run(bin: &[u8]) -> (Stop, String) {
    let mut m = Machine::new(MachineConfig { ram_mib: 16, firmware: false, ..Default::default() });
    m.load(RAM_BASE, bin);
    m.set_entry(RAM_BASE);
    let stop = m.run(400_000_000);
    (stop, String::from_utf8_lossy(&m.take_output()).into_owned())
}

#[test]
fn gcc_torture_and_neon_programs_pass() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../image/cache/tests/bin");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        eprintln!("torture: {} missing (run `make programs`); skipping", dir.display());
        return;
    };
    let only = std::env::var("SUBIMAGO_TEST").ok();
    let mut files: Vec<_> = rd.map(|e| e.unwrap().path()).filter(|p| only.as_ref().is_none_or(|o| p.to_string_lossy().contains(o.as_str()))).collect();
    files.sort();
    let (next, failed, skipped) = (AtomicUsize::new(0), Mutex::new(Vec::new()), AtomicUsize::new(0));
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get()) {
            s.spawn(|| {
                while let Some(p) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let name = p.file_stem().unwrap().to_string_lossy().into_owned();
                    if SKIP.iter().any(|(n, _)| name == *n) {
                        skipped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let (stop, out) = run(&std::fs::read(p).unwrap());
                    if only.is_some() {
                        println!("{name}: {stop:?}\n{out}");
                    }
                    if stop != Stop::Exit(0) {
                        failed.lock().unwrap().push(format!("{name}: {stop:?} {}", out.lines().last().unwrap_or("")));
                    }
                }
            });
        }
    });
    let mut failed = failed.into_inner().unwrap();
    failed.sort();
    eprintln!("{} programs, {} skipped, {} failed", files.len(), skipped.into_inner(), failed.len());
    assert!(failed.is_empty(), "{} failed:\n{}", failed.len(), failed.join("\n"));
}
