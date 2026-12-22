//! The native x86-64 JIT must be invisible: with it on, the machine retires the same instructions
//! and reaches the same state as the interpreter, slice by slice. Needs `make linux` (and
//! `make baremetal`); without them these tests report and pass.
#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use std::{fs, path::PathBuf};
use subimago_machine::{Machine, MachineConfig, Stop, RAM_BASE};

fn file(p: &str) -> Option<Vec<u8>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").join(p);
    let b = fs::read(&path).ok();
    if b.is_none() {
        eprintln!("jit_native: {} missing; skipping", path.display());
    }
    b
}

/// pc, x0..x31, instret
fn state(m: &Machine) -> Vec<u64> {
    let mut v = vec![m.cpu.pc];
    v.extend_from_slice(&m.cpu.regs[..32]); // not the interpreter's scratch slot after them
    v.push(m.cpu.csr.instret);
    v
}

fn compiled(m: &Machine) -> u64 {
    m.cpu.stats.jit_entries
}

#[test]
fn a_hot_loop_gives_identical_results() {
    let Some(prog) = file("image/cache/baremetal/bench.bin") else { return };
    let run = |jit: bool| {
        let mut m = Machine::new(MachineConfig { ram_mib: 16, sbi: false, ..Default::default() });
        if jit {
            m.cpu.jit_enable(0);
            m.cpu.jit_set_threshold(2);
        }
        m.load(RAM_BASE, &prog);
        m.set_entry(RAM_BASE);
        let mut stop = Stop::Budget;
        for _ in 0..5000 {
            stop = m.run(100_000);
            if !matches!(stop, Stop::Budget) {
                break;
            }
        }
        (format!("{stop:?}"), state(&m), compiled(&m))
    };
    let (a, b) = (run(false), run(true));
    assert_eq!(a.0, b.0);
    assert_eq!(a.1, b.1);
    assert!(b.2 > 0, "something was compiled");
}

#[test]
fn linux_boots_in_lock_step_with_and_without_the_jit() {
    let (Some(kernel), Some(initrd)) = (file("image/cache/linux/Image"), file("image/cache/linux/initramfs.cpio.gz")) else { return };
    let make = |jit: bool| {
        let mut m = Machine::new(MachineConfig { ram_mib: 256, sbi: true, fast_forward: true, ..Default::default() });
        if jit {
            m.cpu.jit_enable(0);
            m.cpu.jit_set_threshold(40); // compile nearly everything: the harshest setting
        }
        m.boot_linux(&kernel, Some(&initrd), "console=ttyS0").unwrap();
        m
    };
    let (mut a, mut b) = (make(false), make(true));
    let (mut out_a, mut out_b) = (Vec::new(), Vec::new());
    let slices: usize = std::env::var("JIT_SLICES").ok().and_then(|s| s.parse().ok()).unwrap_or(3000);
    for s in 0..slices {
        let (ra, rb) = (a.run(9973), b.run(9973));
        out_a.extend(a.take_output());
        out_b.extend(b.take_output());
        let (sa, sb) = (state(&a), state(&b));
        let bad = sa.iter().zip(&sb).position(|(x, y)| x != y);
        assert!(bad.is_none() && format!("{ra:?}") == format!("{rb:?}"), "diverged in slice {s} (field {bad:?}: pc, x0..x31, instret): {:x?} vs {:x?}", bad.map(|i| sa[i]), bad.map(|i| sb[i]));
    }
    assert_eq!(out_a, out_b);
    assert!(compiled(&b) > 1000, "compiled code ran {} times", compiled(&b));
}
