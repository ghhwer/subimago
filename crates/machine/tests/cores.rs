//! Linux on four cores, each in a process of its own. Needs
//! `make linux`; without it this reports and passes.

use std::time::{Duration, Instant};
use subimago_machine::{Machine, MachineConfig, Stop};

fn boot() -> Option<Machine> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../image/cache/linux");
    let (Ok(kernel), Ok(initrd)) = (std::fs::read(format!("{dir}/Image")), std::fs::read(format!("{dir}/initramfs.cpio.gz"))) else {
        eprintln!("cores: no kernel in {dir}; skipping");
        return None;
    };
    let mut m = Machine::new(MachineConfig { ram_mib: 256, cores: 4, ..Default::default() });
    m.boot_linux(&kernel, Some(&initrd), "console=ttyS0 quiet panic=-1 rdinit=/init").unwrap();
    Some(m)
}

/// Run until the console shows `text`; returns what it showed.
fn until(m: &mut Machine, text: &str) -> String {
    let (began, mut out) = (Instant::now(), String::new());
    while !out.contains(text) {
        assert!(began.elapsed() < Duration::from_secs(100), "never saw {text:?} in {out}");
        let stop = m.run(1_000_000);
        out += &String::from_utf8_lossy(&m.take_output());
        assert!(matches!(stop, Stop::Budget | Stop::Idle), "{stop:?} after {out}");
    }
    out
}

/// Processes forked by this one that are cores.
#[cfg(target_os = "macos")]
fn children() -> Vec<String> {
    // A core has no name to be seen by here, and this test starts nothing else.
    let found = std::process::Command::new("pgrep").args(["-P", &std::process::id().to_string()]).output().unwrap();
    String::from_utf8_lossy(&found.stdout).split_whitespace().map(String::from).collect()
}

/// Processes forked by this one that are cores.
#[cfg(target_os = "linux")]
fn children() -> Vec<String> {
    let mut found = Vec::new();
    for t in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
        let kids = std::fs::read_to_string(t.path().join("children")).unwrap_or_default();
        found.extend(kids.split_whitespace().filter(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.starts_with("cpu"))).map(String::from));
    }
    found
}

fn work(m: &mut Machine) {
    until(m, "\x1b[6n");
    // Pipes, forks and signals between cores, and memory and disk cache under all of them.
    m.push_input(b"stty -echo; grep -c ^processor /proc/cpuinfo; for k in 1 2 3 4 5 6; do (seq 1 1000 | sort -r | sort -n | gzip | gunzip | md5sum) & done | sort | uniq -c; echo FINI''SHED\n");
    let out = until(m, "FINISHED");
    // `seq 1 1000 | md5sum`
    assert!(out.contains("\n4\r\n") && out.contains("6 53d025127ae99ab79e8502aae2d9bea6"), "{out}");
}

// One test, as it looks at this process's children.
#[test]
fn linux_runs_on_four_processes_and_a_dead_core_stops_the_machine() {
    let Some(mut m) = boot() else { return };
    work(&mut m);
    assert_eq!(children().len(), 4);
    #[cfg(target_os = "linux")]
    {
        let threads = std::fs::read_dir("/proc/self/task").unwrap().flatten().filter(|t| std::fs::read_to_string(t.path().join("comm")).is_ok_and(|c| c.starts_with("cpu") || c.starts_with("devices"))).count();
        assert_eq!(threads, 0);
    }
    m.push_input(b"poweroff -f\n");
    let began = Instant::now();
    while m.run(1_000_000) != Stop::Exit(0) {
        assert!(began.elapsed() < Duration::from_secs(20), "does not power off");
    }
    drop(m);
    assert_eq!(children().len(), 0);

    let mut m = boot().unwrap();
    until(&mut m, "\x1b[6n");
    assert!(std::process::Command::new("kill").args(["-9", &children()[2]]).status().unwrap().success());
    let began = Instant::now();
    while m.run(1_000_000) != Stop::Exit(101) {
        assert!(began.elapsed() < Duration::from_secs(20), "nobody noticed");
    }
    drop(m);
    assert_eq!(children().len(), 0);
}
